//! OMT sender: a TCP server that receivers connect to, plus its mDNS
//! advertisement.
//!
//! Each connected receiver gets a reader thread (which records the frame types
//! it subscribes to) and a writer thread fed by a small bounded queue. Sending
//! never blocks the caller: a receiver whose queue is full simply misses that
//! frame, and one whose socket has failed is dropped. A slow receiver can
//! therefore never stall the application's own loop - the property a live
//! production tool needs most.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::Error;
use crate::discovery::Advertiser;
use crate::metadata::{SenderInfo, Tally};
use crate::protocol::{AudioHeader, FrameHeader, FrameType, VideoHeader, commands, video_flags};
use crate::receive::metadata_frame;
use crate::vmx::{VmxColorSpace, VmxInstance, VmxProfile};

/// The port a sender listens on when its config asks for 0. A fixed default
/// lets a receiver reconnect to the same address across sender restarts; if it
/// is taken the sender falls back to an OS-assigned port and advertises that.
pub const DEFAULT_PORT: u16 = 6960;

/// Pictures queued per receiver before newer ones are dropped for it.
const CLIENT_QUEUE: usize = 4;

/// Blocks of sound queued per receiver before newer ones are dropped for it.
/// Counted apart from the pictures: one connection can carry both (libomt
/// opens one per kind, omt-rs's receivers one for both), and sound comes in
/// blocks of 10 ms or so, several per picture, which would otherwise take the
/// pictures' places and have a picture dropped after a stall of one frame
/// time. 16 blocks are about as long as 4 pictures at 30 fps.
const AUDIO_QUEUE: usize = 16;

/// How long a write to a stalled receiver may block its writer thread before
/// the receiver is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Uncompressed pixel layouts the sender can encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// 8-bit B, G, R, A per pixel, sent without the alpha flag: receivers take
    /// it as opaque.
    Bgra,
    /// 8-bit B, G, R, A per pixel, the color not multiplied by alpha; sent with
    /// the alpha flag so receivers can key on it.
    BgraWithAlpha,
    /// 4:2:2 U Y V Y.
    Uyvy,
    /// UYVY followed by a full-resolution 8-bit alpha plane; sent with the
    /// alpha flag so receivers can key on it.
    Uyva,
}

#[derive(Debug, Clone)]
pub struct SenderConfig {
    /// Source name; published as `MACHINE (name)`.
    pub name: String,
    /// TCP port, or 0 for [`DEFAULT_PORT`].
    pub port: u16,
    pub width: i32,
    pub height: i32,
    /// Frame rate as numerator / denominator.
    pub frame_rate: (i32, i32),
    /// VMX bitrate/fidelity tier ([`Quality::profile`](crate::Quality::profile)).
    /// Never changes the resolution, and stays as set here: a receiver's
    /// quality request (`OMTSettings`) is ignored.
    pub profile: VmxProfile,
    pub color_space: VmxColorSpace,
    /// Publish an mDNS record so receivers can find the sender by name
    /// (never on loopback).
    pub advertise: bool,
    /// The address to listen on. `None` (the default) binds the preferred
    /// interface (see [`crate::net`]), or every interface when none is set;
    /// `Some(127.0.0.1)` keeps the sender on this machine, as tests do.
    pub bind: Option<std::net::Ipv4Addr>,
}

impl SenderConfig {
    pub fn new(name: &str, width: i32, height: i32, frame_rate: (i32, i32)) -> Self {
        Self {
            name: name.to_string(),
            port: 0,
            width,
            height,
            frame_rate,
            profile: VmxProfile::OmtSq,
            color_space: VmxColorSpace::Bt709,
            advertise: true,
            bind: None,
        }
    }
}

/// What happened to one sent frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SendOutcome {
    /// Receivers subscribed to this frame type that were handed the frame.
    pub delivered: usize,
    /// Receivers subscribed to this frame type that were too far behind to
    /// take it. Sustained non-zero values mean a receiver cannot keep up.
    pub dropped: usize,
}

/// Running totals for a sender. Rates are left to the caller: sample twice
/// and divide by the interval.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SenderStats {
    /// Receiver connections (the reference libomt opens two per receiver).
    pub connections: usize,
    pub video_frames: u64,
    pub audio_frames: u64,
    /// Frames not handed to a subscribed receiver because it was behind,
    /// summed over receivers.
    pub video_dropped: u64,
    pub audio_dropped: u64,
    /// Bytes written to receivers' sockets.
    pub bytes_sent: u64,
}

type TallyCallback = Box<dyn Fn(Tally) + Send + Sync>;

/// State the sender shares with its per-receiver threads.
#[derive(Default)]
struct Shared {
    clients: Mutex<Vec<Client>>,
    /// `OMTInfo` XML sent to every receiver on connect.
    sender_info: Mutex<Option<String>>,
    /// Combined tally of all receivers, as last broadcast.
    tally: Mutex<Tally>,
    on_tally: Mutex<Option<TallyCallback>>,
    /// Serialises tally updates: two receivers' threads changing tally at
    /// once must not broadcast or report the results out of order.
    tally_update: Mutex<()>,
    video_frames: AtomicU64,
    audio_frames: AtomicU64,
    video_dropped: AtomicU64,
    audio_dropped: AtomicU64,
    bytes_sent: AtomicU64,
}

impl Shared {
    /// Re-ORs every live receiver's tally; if the result changed, sends it to
    /// all metadata-subscribed receivers (as libomt does) and tells the app.
    fn update_tally(&self) {
        let _in_order = self.tally_update.lock().unwrap();
        let combined = {
            let clients = self.clients.lock().unwrap();
            clients
                .iter()
                .filter(|c| c.state.alive.load(Ordering::Relaxed))
                .fold(Tally::NONE, |t, c| t.or(*c.state.tally.lock().unwrap()))
        };
        {
            let mut last = self.tally.lock().unwrap();
            if *last == combined {
                return;
            }
            *last = combined;
        }
        self.send_metadata(combined.to_xml());
        if let Some(cb) = self.on_tally.lock().unwrap().as_ref() {
            cb(combined);
        }
    }

    /// Queues `xml` for every receiver subscribed to metadata. Metadata never
    /// competes with media for queue space, so it is never dropped.
    fn send_metadata(&self, xml: &str) {
        let frame = Arc::new(metadata_frame(xml));
        for c in self.clients.lock().unwrap().iter() {
            if c.state.metadata.load(Ordering::SeqCst) {
                c.state.pending.lock().unwrap().push_back(frame.clone());
            }
        }
    }
}

/// What a connection's reader thread learns, shared with the sender.
#[derive(Default)]
struct ClientState {
    video: AtomicBool,
    audio: AtomicBool,
    metadata: AtomicBool,
    /// This receiver's own program/preview tally.
    tally: Mutex<Tally>,
    /// Cleared when the connection's reader exits; a dead receiver's tally no
    /// longer counts.
    alive: AtomicBool,
    /// Metadata waiting for the writer thread, ahead of queued media.
    pending: Mutex<VecDeque<Arc<Vec<u8>>>>,
    /// Pictures and blocks of sound in the queue to the writer thread.
    queued_video: AtomicUsize,
    queued_audio: AtomicUsize,
}

impl ClientState {
    /// How many frames of a kind are queued, and how many may be.
    fn queued(&self, kind: FrameKind) -> (&AtomicUsize, usize) {
        match kind {
            FrameKind::Video => (&self.queued_video, CLIENT_QUEUE),
            FrameKind::Audio => (&self.queued_audio, AUDIO_QUEUE),
        }
    }
}

/// A connected receiver plus the frame types it subscribed to. Per the OMT
/// spec a sender must not send a type until the receiver subscribes, and the
/// reference libomt opens *separate* video-only and audio-only connections -
/// so sending every type to every connection corrupts the video channel's
/// ordering and starves the audio channel.
struct Client {
    tx: SyncSender<(FrameKind, Arc<Vec<u8>>)>,
    state: Arc<ClientState>,
    /// Kept only to shut the socket down on eviction or teardown, which
    /// unblocks the client's reader and writer threads.
    stream: TcpStream,
}

pub struct Sender {
    /// Created on the first video frame (and again after a format change), so
    /// a sender can exist before its video format is known.
    encoder: Option<VmxInstance>,
    encoded: Vec<u8>,
    shared: Arc<Shared>,
    config: SenderConfig,
    port: u16,
    _advertiser: Option<Advertiser>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

/// Has the encoder and the buffer for its frames touch all their memory, by
/// encoding noise. Otherwise the first picture does it, and comes up to two
/// frame times late at 2160p60.
fn warm_up(encoder: &mut VmxInstance, encoded: &mut Vec<u8>, width: i32, height: i32) {
    let mut seed = 1u32;
    let line: Vec<u8> = std::iter::repeat_with(|| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as u8
    })
    .take(width as usize * 2)
    .collect();
    let mut noise = line.repeat(height as usize);
    encoded.resize((width * height * 4) as usize, 0);
    if encoder.encode_uyvy(&mut noise, width * 2).is_ok() {
        encoder.save_to(encoded);
    }
    // The noise had an effect on it; this is what an encoder starts with.
    encoder.set_quality(80);
}

impl Sender {
    pub fn new(config: SenderConfig) -> Result<Self, Error> {
        // Fail fast on a configured size the codec rejects; a 0x0 config is
        // allowed and means "set later with set_video_format".
        let mut encoded = Vec::new();
        let encoder = if config.width > 0 && config.height > 0 {
            let mut encoder = Self::encoder_for(&config)?;
            warm_up(&mut encoder, &mut encoded, config.width, config.height);
            Some(encoder)
        } else {
            None
        };
        // Advertise the port actually bound: advertising a requested 0 would
        // publish port 0, and receivers would hang at "connecting".
        let want = if config.port == 0 {
            DEFAULT_PORT
        } else {
            config.port
        };
        let bind = config.bind.unwrap_or_else(crate::net::bind_ip);
        let listener = TcpListener::bind((bind, want)).or_else(|_| TcpListener::bind((bind, 0)))?;
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(want);
        listener.set_nonblocking(true)?;
        // A sender on loopback can't be reached from elsewhere, and mDNS
        // would open its sockets on every interface: it isn't advertised.
        let advertiser = if config.advertise && !bind.is_loopback() {
            Advertiser::new(&config.name, port)
        } else {
            None
        };

        let shared: Arc<Shared> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let accept_thread = {
            let shared = shared.clone();
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("omt-accept".into())
                .spawn(move || accept_loop(listener, shared, stop))?
        };
        Ok(Self {
            encoder,
            encoded,
            shared,
            config,
            port,
            _advertiser: advertiser,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    fn encoder_for(config: &SenderConfig) -> Result<VmxInstance, Error> {
        let (w, h) = (config.width, config.height);
        if w <= 0 || h <= 0 {
            return Err(Error::Codec(format!("invalid video size {w}x{h}")));
        }
        VmxInstance::new(w, h, config.profile, config.color_space)
            .ok_or_else(|| Error::Codec("VMX_Create failed".into()))
    }

    /// Changes the video size and rate, for senders whose format is learned
    /// after creation (or changes mid-stream). Takes effect on the next frame.
    pub fn set_video_format(&mut self, width: i32, height: i32, frame_rate: (i32, i32)) {
        let c = &mut self.config;
        if (c.width, c.height) != (width, height) {
            self.encoder = None;
        }
        c.width = width;
        c.height = height;
        c.frame_rate = frame_rate;
    }

    /// Changes the color space the pictures have and their header names.
    /// Takes effect on the next frame.
    pub fn set_color_space(&mut self, color_space: VmxColorSpace) {
        if self.config.color_space != color_space {
            self.config.color_space = color_space;
            self.encoder = None;
        }
    }

    /// The TCP port receivers connect to.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Currently connected receiver connections (the reference libomt opens
    /// two per receiver: one for video, one for audio).
    pub fn connections(&self) -> usize {
        self.shared.clients.lock().unwrap().len()
    }

    /// Sets (or with `None` clears) what this sender says about itself.
    /// Sent to receivers already connected and to every later one.
    pub fn set_sender_info(&self, info: Option<&SenderInfo>) {
        let xml = info.map(SenderInfo::to_xml);
        if let Some(xml) = &xml {
            self.shared.send_metadata(xml);
        }
        *self.shared.sender_info.lock().unwrap() = xml;
    }

    /// The combined tally of every connected receiver: on program if any
    /// receiver has this source on program, likewise preview.
    pub fn tally(&self) -> Tally {
        *self.shared.tally.lock().unwrap()
    }

    /// Calls `f` with the combined tally whenever it changes. It runs on a
    /// connection thread: keep it short and don't call back into the sender.
    pub fn on_tally_changed(&self, f: impl Fn(Tally) + Send + Sync + 'static) {
        *self.shared.on_tally.lock().unwrap() = Some(Box::new(f));
    }

    /// Running totals since the sender started.
    pub fn statistics(&self) -> SenderStats {
        let s = &self.shared;
        SenderStats {
            connections: self.connections(),
            video_frames: s.video_frames.load(Ordering::Relaxed),
            audio_frames: s.audio_frames.load(Ordering::Relaxed),
            video_dropped: s.video_dropped.load(Ordering::Relaxed),
            audio_dropped: s.audio_dropped.load(Ordering::Relaxed),
            bytes_sent: s.bytes_sent.load(Ordering::Relaxed),
        }
    }

    /// Encodes and sends one video frame. `pixels` must be exactly the
    /// configured size in `format`; `stride` is bytes per row of the first
    /// plane. `timestamp` is in OMT ticks (100 ns), on the same clock as the
    /// audio sent alongside it.
    pub fn send_video(
        &mut self,
        format: PixelFormat,
        pixels: &mut [u8],
        stride: i32,
        timestamp: i64,
    ) -> Result<SendOutcome, Error> {
        let (w, h) = (self.config.width, self.config.height);
        if self.encoder.is_none() {
            self.encoder = Some(Self::encoder_for(&self.config)?);
        }
        let encoder = self.encoder.as_mut().unwrap();
        let first_plane = stride.max(0) as usize * h.max(0) as usize;
        let size = match format {
            PixelFormat::Bgra | PixelFormat::BgraWithAlpha | PixelFormat::Uyvy => first_plane,
            PixelFormat::Uyva => first_plane + first_plane / 2,
        };
        if pixels.len() < size {
            return Err(Error::Codec(format!(
                "{} bytes is too small for a {w}x{h} frame",
                pixels.len()
            )));
        }
        let result = match format {
            PixelFormat::Bgra | PixelFormat::BgraWithAlpha => encoder.encode_bgra(pixels, stride),
            PixelFormat::Uyvy => encoder.encode_uyvy(pixels, stride),
            PixelFormat::Uyva => encoder.encode_uyva(pixels, stride),
        };
        let flags = match format {
            PixelFormat::Uyva | PixelFormat::BgraWithAlpha => video_flags::ALPHA,
            PixelFormat::Bgra | PixelFormat::Uyvy => 0,
        };
        self.send_encoded(result, flags, timestamp)
    }

    /// Sends one frame of 8-bit R, G, B, A per pixel, like [`Self::send_video`]:
    /// with `alpha` flagged so that receivers can key on it (the color not
    /// multiplied by it), else as an opaque picture. Needs no change of the
    /// bytes' order beforehand, which at 2160p takes as long as the encoding.
    pub fn send_rgba(
        &mut self,
        pixels: &[u8],
        stride: i32,
        alpha: bool,
        timestamp: i64,
    ) -> Result<SendOutcome, Error> {
        let (w, h) = (self.config.width, self.config.height);
        if self.encoder.is_none() {
            self.encoder = Some(Self::encoder_for(&self.config)?);
        }
        if pixels.len() < stride.max(0) as usize * h.max(0) as usize {
            return Err(Error::Codec(format!(
                "{} bytes is too small for a {w}x{h} frame",
                pixels.len()
            )));
        }
        let encoder = self.encoder.as_mut().unwrap();
        let (result, flags) = if alpha {
            (encoder.encode_rgba(pixels, stride), video_flags::ALPHA)
        } else {
            (encoder.encode_rgbx(pixels, stride), 0)
        };
        self.send_encoded(result, flags, timestamp)
    }

    /// Hands the frame that the encoder made to every receiver.
    fn send_encoded(
        &mut self,
        result: Result<(), i32>,
        flags: i32,
        timestamp: i64,
    ) -> Result<SendOutcome, Error> {
        result.map_err(|e| Error::Codec(format!("VMX encode failed ({e})")))?;
        let (w, h) = (self.config.width, self.config.height);
        let encoder = self.encoder.as_mut().unwrap();
        // VMX output is bounded by the uncompressed size.
        self.encoded.resize((w * h * 4) as usize, 0);
        let len = encoder.save_to(&mut self.encoded);
        if len <= 0 {
            return Err(Error::Codec("VMX_SaveTo returned no data".into()));
        }
        let blob = self.video_blob(len as usize, flags, timestamp);
        Ok(self.broadcast(blob, FrameKind::Video))
    }

    /// Sends an already VMX-encoded frame of the configured size unchanged.
    pub fn send_vmx(
        &mut self,
        vmx: &[u8],
        flags: i32,
        timestamp: i64,
    ) -> Result<SendOutcome, Error> {
        if self.encoded.len() < vmx.len() {
            self.encoded.resize(vmx.len(), 0);
        }
        self.encoded[..vmx.len()].copy_from_slice(vmx);
        let blob = self.video_blob(vmx.len(), flags, timestamp);
        Ok(self.broadcast(blob, FrameKind::Video))
    }

    /// Sends audio as OMT's FPA1: 32-bit float, *planar* (all of channel 0,
    /// then all of channel 1, ...). `planar.len()` must be a multiple of
    /// `channels`.
    pub fn send_audio(
        &mut self,
        sample_rate: i32,
        channels: i32,
        planar: &[f32],
        timestamp: i64,
    ) -> Result<SendOutcome, Error> {
        let channels = channels.clamp(1, 32);
        let samples_per_channel = planar.len() / channels as usize;
        if samples_per_channel == 0 {
            return Ok(SendOutcome::default());
        }
        let used = samples_per_channel * channels as usize;
        let audio_header = AudioHeader {
            codec: *b"FPA1",
            sample_rate,
            samples_per_channel: samples_per_channel as i32,
            channels,
            active_channels: if channels >= 32 {
                u32::MAX
            } else {
                (1u32 << channels) - 1
            },
            reserved1: 0,
        };
        let header = FrameHeader {
            version: 1,
            frame_type: FrameType::Audio,
            timestamp,
            metadata_length: 0,
            data_length: (AudioHeader::SIZE + used * 4) as i32,
        };
        let mut blob = Vec::with_capacity(FrameHeader::SIZE + AudioHeader::SIZE + used * 4);
        blob.extend_from_slice(&header.to_bytes());
        blob.extend_from_slice(&audio_header.to_bytes());
        for s in &planar[..used] {
            blob.extend_from_slice(&s.to_le_bytes());
        }
        Ok(self.broadcast(Arc::new(blob), FrameKind::Audio))
    }

    fn video_blob(&self, len: usize, flags: i32, timestamp: i64) -> Arc<Vec<u8>> {
        let c = &self.config;
        let video_header = VideoHeader {
            codec: *b"VMX1",
            width: c.width,
            height: c.height,
            frame_rate_n: c.frame_rate.0,
            frame_rate_d: c.frame_rate.1.max(1),
            aspect_ratio: c.width as f32 / c.height.max(1) as f32,
            flags,
            color_space: c.color_space as i32,
        };
        let header = FrameHeader {
            version: 1,
            frame_type: FrameType::Video,
            timestamp,
            metadata_length: 0,
            data_length: (VideoHeader::SIZE + len) as i32,
        };
        // Serialized once; each receiver's queue gets a refcounted handle.
        let mut blob = Vec::with_capacity(FrameHeader::SIZE + VideoHeader::SIZE + len);
        blob.extend_from_slice(&header.to_bytes());
        blob.extend_from_slice(&video_header.to_bytes());
        blob.extend_from_slice(&self.encoded[..len]);
        Arc::new(blob)
    }

    fn broadcast(&self, blob: Arc<Vec<u8>>, kind: FrameKind) -> SendOutcome {
        let mut outcome = SendOutcome::default();
        let mut clients = self.shared.clients.lock().unwrap();
        clients.retain(|c| {
            let subscribed = match kind {
                FrameKind::Video => &c.state.video,
                FrameKind::Audio => &c.state.audio,
            };
            if !subscribed.load(Ordering::Relaxed) {
                return true; // connected, not (yet) subscribed to this type
            }
            // Behind: drop this frame for it, keep the receiver.
            let (queued, limit) = c.state.queued(kind);
            if queued.load(Ordering::Relaxed) >= limit {
                outcome.dropped += 1;
                return true;
            }
            queued.fetch_add(1, Ordering::Relaxed);
            match c.tx.try_send((kind, blob.clone())) {
                Ok(()) => {
                    outcome.delivered += 1;
                    true
                }
                // The channel holds both kinds' limits, so only as a safeguard.
                Err(TrySendError::Full(_)) => {
                    queued.fetch_sub(1, Ordering::Relaxed);
                    outcome.dropped += 1;
                    true
                }
                // Writer thread gone (socket error): evict.
                Err(TrySendError::Disconnected(_)) => {
                    let _ = c.stream.shutdown(Shutdown::Both);
                    false
                }
            }
        });
        drop(clients);
        let (frames, dropped) = match kind {
            FrameKind::Video => (&self.shared.video_frames, &self.shared.video_dropped),
            FrameKind::Audio => (&self.shared.audio_frames, &self.shared.audio_dropped),
        };
        frames.fetch_add(1, Ordering::Relaxed);
        dropped.fetch_add(outcome.dropped as u64, Ordering::Relaxed);
        outcome
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for c in self.shared.clients.lock().unwrap().iter() {
            let _ = c.stream.shutdown(Shutdown::Both);
        }
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

#[derive(Clone, Copy)]
enum FrameKind {
    Video,
    Audio,
}

fn accept_loop(listener: TcpListener, shared: Arc<Shared>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if let Some(client) = start_client(stream, &shared) {
                    shared.clients.lock().unwrap().push(client);
                    // A tally the receiver sent before it was listed here
                    // was left out of the combined tally: count it now.
                    shared.update_tally();
                }
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn start_client(stream: TcpStream, shared: &Arc<Shared>) -> Option<Client> {
    // Accepted sockets inherit the listener's non-blocking flag; OMT writes
    // are blocking (on the writer thread, never the caller's).
    stream.set_nonblocking(false).ok();
    stream.set_nodelay(true).ok();
    stream.set_write_timeout(Some(WRITE_TIMEOUT)).ok();
    let state = Arc::new(ClientState {
        alive: AtomicBool::new(true),
        ..Default::default()
    });
    // As libomt does on accept: sender info (if any) and the current combined
    // tally go to every new connection, before it has subscribed to anything.
    {
        let mut pending = state.pending.lock().unwrap();
        if let Some(info) = shared.sender_info.lock().unwrap().as_deref() {
            pending.push_back(Arc::new(metadata_frame(info)));
        }
        let tally = *shared.tally.lock().unwrap();
        pending.push_back(Arc::new(metadata_frame(tally.to_xml())));
    }
    let rx_stream = stream.try_clone().ok()?;
    let (rx_state, rx_shared) = (state.clone(), shared.clone());
    std::thread::Builder::new()
        .name("omt-client-rx".into())
        .spawn(move || {
            read_from_receiver(rx_stream, &rx_state, &rx_shared);
            // Gone: its tally no longer counts.
            rx_state.alive.store(false, Ordering::Relaxed);
            rx_shared.update_tally();
        })
        .ok()?;
    // Blocking writes are fine on this thread and keep each frame atomic on
    // the wire; the caller drops media frames when the queue is full.
    // Metadata goes through `pending`, checked between media frames.
    let (tx, rx) = sync_channel::<(FrameKind, Arc<Vec<u8>>)>(CLIENT_QUEUE + AUDIO_QUEUE);
    let mut wr = stream.try_clone().ok()?;
    let (wr_state, wr_shared) = (state.clone(), shared.clone());
    std::thread::Builder::new()
        .name("omt-client-tx".into())
        .spawn(move || {
            let mut write = |buf: &[u8]| -> bool {
                if wr.write_all(buf).is_err() {
                    return false;
                }
                wr_shared
                    .bytes_sent
                    .fetch_add(buf.len() as u64, Ordering::Relaxed);
                true
            };
            'outer: loop {
                loop {
                    let next = wr_state.pending.lock().unwrap().pop_front();
                    let Some(buf) = next else { break };
                    if !write(&buf) {
                        break 'outer;
                    }
                }
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok((kind, buf)) => {
                        wr_state.queued(kind).0.fetch_sub(1, Ordering::Relaxed);
                        if !write(&buf) {
                            break;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            let _ = wr.shutdown(Shutdown::Both);
        })
        .ok()?;
    Some(Client { tx, state, stream })
}

/// Reads what a receiver sends: subscriptions (exact strings, as the OMT spec
/// and libomt require) and tally. Exits on disconnect or teardown.
fn read_from_receiver(mut stream: TcpStream, state: &ClientState, shared: &Shared) {
    let mut header = [0u8; FrameHeader::SIZE];
    loop {
        if stream.read_exact(&mut header).is_err() {
            return;
        }
        let Ok(h) = FrameHeader::from_bytes(&header) else {
            return;
        };
        let body_len = h.data_length.max(0) as usize;
        if body_len > 1 << 20 {
            return; // receivers send only small metadata; this is not OMT
        }
        let mut body = vec![0u8; body_len];
        if stream.read_exact(&mut body).is_err() {
            return;
        }
        if h.frame_type != FrameType::Metadata {
            continue;
        }
        // The reference sends raw UTF-8 with no null; tolerate one anyway.
        let xml = std::str::from_utf8(&body)
            .unwrap_or("")
            .trim_end_matches('\0');
        match xml {
            commands::SUBSCRIBE_VIDEO => state.video.store(true, Ordering::Relaxed),
            commands::SUBSCRIBE_AUDIO => state.audio.store(true, Ordering::Relaxed),
            commands::SUBSCRIBE_METADATA => {
                state.metadata.store(true, Ordering::SeqCst);
                // Changes are broadcast only to metadata subscribers, so one
                // that happened while this subscribe was in flight would be
                // missed for good. Send the current state now; a duplicate of
                // what went out on accept is harmless.
                let mut pending = state.pending.lock().unwrap();
                if let Some(info) = shared.sender_info.lock().unwrap().as_deref() {
                    pending.push_back(Arc::new(metadata_frame(info)));
                }
                let tally = *shared.tally.lock().unwrap();
                pending.push_back(Arc::new(metadata_frame(tally.to_xml())));
            }
            _ => {
                if let Some(tally) = Tally::from_xml(xml) {
                    *state.tally.lock().unwrap() = tally;
                    shared.update_tally();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sound sent along with the pictures doesn't take their places in a
    /// receiver's queue: a receiver behind by a few pictures still gets every
    /// one of them, and the sound too.
    #[test]
    fn sound_leaves_the_pictures_their_places_in_the_queue() {
        let mut config = SenderConfig::new("queue", 64, 64, (30, 1));
        config.advertise = false;
        config.bind = Some(std::net::Ipv4Addr::LOCALHOST);
        let tx = Sender::new(config).unwrap();
        // A receiver subscribed to both, whose writer hasn't taken anything.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let state = Arc::new(ClientState::default());
        state.video.store(true, Ordering::Relaxed);
        state.audio.store(true, Ordering::Relaxed);
        let (queue, _writer) = sync_channel(CLIENT_QUEUE + AUDIO_QUEUE);
        tx.shared.clients.lock().unwrap().push(Client {
            tx: queue,
            state,
            stream,
        });
        let blob = Arc::new(vec![0u8; 16]);
        let send = |kind, n| -> SendOutcome {
            (0..n).fold(SendOutcome::default(), |all, _| {
                let one = tx.broadcast(blob.clone(), kind);
                SendOutcome {
                    delivered: all.delivered + one.delivered,
                    dropped: all.dropped + one.dropped,
                }
            })
        };
        // Three blocks of 10 ms with each picture at 30 fps.
        let (mut pictures, mut sound) = (SendOutcome::default(), SendOutcome::default());
        for _ in 0..CLIENT_QUEUE {
            let s = send(FrameKind::Audio, 3);
            let p = send(FrameKind::Video, 1);
            sound = SendOutcome {
                delivered: sound.delivered + s.delivered,
                dropped: sound.dropped + s.dropped,
            };
            pictures = SendOutcome {
                delivered: pictures.delivered + p.delivered,
                dropped: pictures.dropped + p.dropped,
            };
        }
        assert_eq!((pictures.delivered, pictures.dropped), (CLIENT_QUEUE, 0));
        assert_eq!((sound.delivered, sound.dropped), (3 * CLIENT_QUEUE, 0));
        // Beyond the pictures' share a picture is dropped; sound still has room.
        assert_eq!(send(FrameKind::Video, 1).dropped, 1);
        let rest = AUDIO_QUEUE - 3 * CLIENT_QUEUE;
        assert_eq!(send(FrameKind::Audio, rest).delivered, rest);
        assert_eq!(send(FrameKind::Audio, 1).dropped, 1);
    }

    /// Warming the encoder up leaves no trace in the pictures.
    #[test]
    fn a_warm_encoder_makes_the_same_pictures() {
        let (w, h) = (1280, 720);
        let picture = |n: usize| -> Vec<u8> { (0..w * h * 2).map(|i| ((i / 7 + i / 2560 * 3 + n * 40) % 200 + 20) as u8).collect() };
        for profile in [VmxProfile::OmtLq, VmxProfile::OmtSq, VmxProfile::OmtHq] {
            let new = || VmxInstance::new(w as i32, h as i32, profile, VmxColorSpace::Bt709).unwrap();
            let (mut cold, mut warm) = (new(), new());
            let (mut a, mut b) = (vec![0; w * h * 4], Vec::new());
            warm_up(&mut warm, &mut b, w as i32, h as i32);
            for n in 0..5 {
                cold.encode_uyvy(&mut picture(n), w as i32 * 2).unwrap();
                warm.encode_uyvy(&mut picture(n), w as i32 * 2).unwrap();
                let (la, lb) = (cold.save_to(&mut a), warm.save_to(&mut b));
                assert!(la > 0 && a[..la as usize] == b[..lb as usize], "{profile:?}, picture {n}: {la} and {lb} bytes");
            }
        }
    }
}

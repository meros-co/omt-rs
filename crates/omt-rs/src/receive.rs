//! OMT receiver: connects to a sender, subscribes, and yields frames.
//!
//! Two forms with the same behaviour: [`BlockingReceiver`] on `std::net` (for
//! threads, e.g. a GStreamer source element) and, with the `tokio` feature,
//! [`Receiver`] on tokio. Video arrives VMX-compressed; decode it with
//! [`crate::vmx::VmxDecoder`] or a [`crate::vmx::VmxInstance`] of your own.

use bytes::Bytes;

use crate::Error;
use crate::metadata::{SenderInfo, Tally};
use crate::protocol::{AudioHeader, FrameHeader, FrameType, VideoHeader, commands};

pub use crate::quality::Quality;

#[derive(Debug, Clone, Copy)]
pub struct ReceiverOptions {
    pub video: bool,
    pub audio: bool,
    /// Subscribe to the sender's metadata: the combined tally it broadcasts
    /// when any receiver's tally changes, and any custom metadata. libomt's
    /// receiver subscribes on one of its two connections.
    pub metadata: bool,
    /// Ask the sender for this quality; `None` keeps the sender's default. It
    /// is a request: libomt's senders may follow it, while this crate's
    /// [`Sender`](crate::Sender) ignores it and keeps encoding at its
    /// configured profile.
    pub quality: Option<Quality>,
}

impl Default for ReceiverOptions {
    fn default() -> Self {
        Self {
            video: true,
            audio: true,
            metadata: false,
            quality: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub header: VideoHeader,
    /// OMT ticks (100 ns), on the sender's clock.
    pub timestamp: i64,
    /// The compressed picture (codec in `header.codec`, normally VMX1).
    pub data: Bytes,
    /// Per-frame metadata XML, if the sender attached any.
    pub metadata: Bytes,
}

#[derive(Debug, Clone)]
pub struct AudioFrame {
    pub header: AudioHeader,
    /// OMT ticks (100 ns), on the same clock as video.
    pub timestamp: i64,
    /// 32-bit float, planar: `samples_per_channel` samples of channel 0, then
    /// channel 1, ...
    pub planar: Vec<f32>,
}

#[derive(Debug, Clone)]
pub enum Frame {
    Video(VideoFrame),
    Audio(AudioFrame),
    Metadata { timestamp: i64, xml: String },
}

/// Resolves a receiver target: a literal `host:port` (the last segment is a
/// numeric port) is used as-is; anything else is treated as a discovered
/// source name (`MACHINE (Name)`) and resolved over mDNS. Blocks up to
/// `timeout_ms` for a name.
pub fn resolve_target(target: &str, timeout_ms: u64) -> Result<String, Error> {
    let is_hostport = target
        .rsplit_once(':')
        .is_some_and(|(_, p)| p.parse::<u16>().is_ok());
    if is_hostport {
        return Ok(target.to_string());
    }
    crate::discovery::resolve(target, timeout_ms)
        .ok_or_else(|| Error::NotFound(format!("OMT source '{target}' not found")))
}

/// How long name resolution waits before giving up.
const RESOLVE_TIMEOUT_MS: u64 = 3000;

/// The metadata frames a receiver sends after connecting, in order.
fn hello(options: &ReceiverOptions) -> Vec<Vec<u8>> {
    let mut xml = Vec::new();
    if options.metadata {
        xml.push(commands::SUBSCRIBE_METADATA.to_string());
    }
    if options.video {
        xml.push(commands::SUBSCRIBE_VIDEO.to_string());
    }
    if options.audio {
        xml.push(commands::SUBSCRIBE_AUDIO.to_string());
    }
    if let Some(q) = options.quality {
        xml.push(format!(r#"<OMTSettings Quality="{}" />"#, q.as_str()));
    }
    xml.iter().map(|x| metadata_frame(x)).collect()
}

/// A metadata frame as the reference libomt writes one: the XML in the DATA
/// region as raw UTF-8 with NO null terminator, and MetadataLength = 0. The
/// 1.0 spec text says "including null character", but the reference sender's
/// subscribe handling is an exact string compare with no null stripping, so a
/// null makes it ignore the subscribe and never send anything.
pub fn metadata_frame(xml: &str) -> Vec<u8> {
    let header = FrameHeader {
        version: 1,
        frame_type: FrameType::Metadata,
        timestamp: 0,
        metadata_length: 0,
        data_length: xml.len() as i32,
    };
    let mut out = header.to_bytes().to_vec();
    out.extend_from_slice(xml.as_bytes());
    out
}

/// Parses a frame body. `Ok(None)` for a frame to skip: a truncated audio
/// frame, which some senders emit as a keep-alive, or a video frame with no
/// picture (no size or no data) or a size that no decoder can take.
fn parse(header: &FrameHeader, body: Vec<u8>) -> Result<Option<Frame>, Error> {
    let meta_len = header.metadata_length as usize;
    match header.frame_type {
        FrameType::Video => {
            if body.len() < VideoHeader::SIZE + meta_len {
                return Err(Error::Protocol("OMT video frame too short".into()));
            }
            let video = VideoHeader::from_bytes(body[..VideoHeader::SIZE].try_into().unwrap());
            let body = Bytes::from(body);
            let data_end = body.len() - meta_len;
            let (max_width, max_height) = crate::vmx::MAX_SIZE;
            if !(1..=max_width).contains(&video.width)
                || !(1..=max_height).contains(&video.height)
                || data_end == VideoHeader::SIZE
            {
                return Ok(None);
            }
            Ok(Some(Frame::Video(VideoFrame {
                header: video,
                timestamp: header.timestamp,
                data: body.slice(VideoHeader::SIZE..data_end),
                metadata: body.slice(data_end..),
            })))
        }
        FrameType::Audio => {
            if body.len() < AudioHeader::SIZE + meta_len {
                return Ok(None);
            }
            let audio = AudioHeader::from_bytes(body[..AudioHeader::SIZE].try_into().unwrap());
            let planar = body[AudioHeader::SIZE..body.len() - meta_len]
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            Ok(Some(Frame::Audio(AudioFrame {
                header: audio,
                timestamp: header.timestamp,
                planar,
            })))
        }
        FrameType::Metadata => {
            let xml = String::from_utf8_lossy(&body)
                .trim_end_matches('\0')
                .to_string();
            Ok(Some(Frame::Metadata {
                timestamp: header.timestamp,
                xml,
            }))
        }
    }
}

/// Largest frame body accepted (8K VMX HQ is well under this).
const MAX_BODY: usize = 256 << 20;

fn body_len(header: &FrameHeader) -> Result<usize, Error> {
    let len = header.data_length.max(0) as usize;
    if len > MAX_BODY {
        return Err(Error::Protocol(format!(
            "OMT frame of {len} bytes is implausibly large"
        )));
    }
    Ok(len)
}

/// Running totals for a receiver connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReceiverStats {
    pub video_frames: u64,
    pub audio_frames: u64,
    pub metadata_frames: u64,
    /// Bytes read from the sender, headers included.
    pub bytes_received: u64,
}

/// What a receiver has learned from the sender's metadata so far.
#[derive(Default)]
struct Learned {
    stats: ReceiverStats,
    sender_info: Option<SenderInfo>,
    sender_tally: Tally,
}

impl Learned {
    fn note(&mut self, header: &FrameHeader, frame: &Frame) {
        self.stats.bytes_received +=
            (FrameHeader::SIZE + header.data_length.max(0) as usize) as u64;
        match frame {
            Frame::Video(_) => self.stats.video_frames += 1,
            Frame::Audio(_) => self.stats.audio_frames += 1,
            Frame::Metadata { xml, .. } => {
                self.stats.metadata_frames += 1;
                if let Some(info) = SenderInfo::from_xml(xml) {
                    self.sender_info = Some(info);
                } else if let Some(tally) = Tally::from_xml(xml) {
                    self.sender_tally = tally;
                }
            }
        }
    }
}

/// Assembles frames from a sender's byte stream, for both receivers.
///
/// A read timeout, or an async read that is dropped, can land part way
/// through a frame. Keeping what arrived lets the next read carry on instead
/// of losing those bytes and misreading every frame after them.
#[derive(Default)]
struct FrameReader {
    /// Bytes of a frame read so far.
    partial: Vec<u8>,
    learned: Learned,
    /// The sender went without closing the connection.
    vanished: bool,
}

/// What a [`FrameReader`] needs or has.
enum Step {
    /// Read until `partial` holds this many bytes, then ask again.
    Read(usize),
    Frame(Frame),
}

impl FrameReader {
    /// The error for a connection that broke.
    fn lost(&mut self, e: std::io::Error) -> Error {
        self.vanished = peer_watch::vanished(&e);
        Error::Disconnected(e.to_string())
    }

    fn step(&mut self) -> Result<Step, Error> {
        loop {
            // Header first, then the body its length announces.
            if self.partial.len() < FrameHeader::SIZE {
                return Ok(Step::Read(FrameHeader::SIZE));
            }
            let header =
                FrameHeader::from_bytes(self.partial[..FrameHeader::SIZE].try_into().unwrap())?;
            let total = FrameHeader::SIZE + body_len(&header)?;
            if self.partial.len() < total {
                return Ok(Step::Read(total));
            }
            let body = self.partial.split_off(FrameHeader::SIZE);
            self.partial.clear();
            if let Some(frame) = parse(&header, body)? {
                self.learned.note(&header, &frame);
                return Ok(Step::Frame(frame));
            }
        }
    }
}

/// The error for a sender that closed its end.
fn closed() -> Error {
    Error::Disconnected("connection closed".into())
}

// ───────────────────────────── blocking ─────────────────────────────

/// Sends metadata (tally, custom XML) on a [`BlockingReceiver`]'s connection
/// from any thread, while another thread is blocked in `next_frame`.
#[derive(Clone)]
pub struct ReceiverControl {
    stream: std::sync::Arc<std::sync::Mutex<std::net::TcpStream>>,
}

impl ReceiverControl {
    /// Tells the sender whether this receiver has its source on program /
    /// preview. The sender combines every receiver's tally.
    pub fn send_tally(&self, tally: Tally) -> Result<(), Error> {
        self.send_metadata(tally.to_xml())
    }

    pub fn send_metadata(&self, xml: &str) -> Result<(), Error> {
        use std::io::Write;
        let mut stream = self.stream.lock().unwrap();
        stream.write_all(&metadata_frame(xml))?;
        Ok(())
    }

    /// Unblocks a `next_frame` waiting on another thread (it returns
    /// `Disconnected`).
    pub fn shutdown(&self) {
        let _ = self
            .stream
            .lock()
            .unwrap()
            .shutdown(std::net::Shutdown::Both);
    }
}

/// Receiver on `std::net`.
pub struct BlockingReceiver {
    stream: std::net::TcpStream,
    target: String,
    reader: FrameReader,
}

impl BlockingReceiver {
    /// Connects to `target` (a `host:port` or a discovered source name) and
    /// subscribes per `options`.
    pub fn connect(target: &str, options: ReceiverOptions) -> Result<Self, Error> {
        use std::io::Write;
        let addr = resolve_target(target, RESOLVE_TIMEOUT_MS)?;
        log::info!("OMT: connecting to '{target}' -> {addr}");
        let mut stream = std::net::TcpStream::connect(&addr).map_err(|e| {
            Error::Io(std::io::Error::new(
                e.kind(),
                format!("OMT connect {addr}: {e}"),
            ))
        })?;
        stream.set_nodelay(true).ok();
        peer_watch::notice_vanished(&stream)?;
        for frame in hello(&options) {
            stream.write_all(&frame)?;
        }
        Ok(Self {
            stream,
            target: addr,
            reader: FrameReader::default(),
        })
    }

    /// A handle for sending tally and metadata from other threads.
    pub fn control(&self) -> Result<ReceiverControl, Error> {
        Ok(ReceiverControl {
            stream: std::sync::Arc::new(std::sync::Mutex::new(self.stream.try_clone()?)),
        })
    }

    pub fn statistics(&self) -> ReceiverStats {
        self.reader.learned.stats
    }

    /// What the sender says about itself (its `OMTInfo`), once received.
    /// libomt senders send it on connect when they have it set.
    pub fn sender_info(&self) -> Option<&SenderInfo> {
        self.reader.learned.sender_info.as_ref()
    }

    /// The combined tally of all of the sender's receivers, as the sender
    /// last reported it (needs `metadata: true` to see changes).
    pub fn sender_tally(&self) -> Tally {
        self.reader.learned.sender_tally
    }

    /// The resolved `host:port`.
    pub fn address(&self) -> &str {
        &self.target
    }

    /// Bounds how long [`next_frame`](Self::next_frame) waits; `None` waits
    /// forever. A timeout surfaces as `Error::Io` with kind `WouldBlock` or
    /// `TimedOut` ([`Error::is_timeout`]), and is safe even part way through a
    /// frame: the bytes read so far are kept and the next call continues from
    /// them.
    pub fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> Result<(), Error> {
        Ok(self.stream.set_read_timeout(timeout)?)
    }

    /// Whether the connection ended because the sender vanished (its power,
    /// its cable, its Wi-Fi) without closing it, which is noticed 15 s after
    /// the last sign of it. A sender that only sends nothing stays connected.
    pub fn sender_vanished(&self) -> bool {
        self.reader.vanished
    }

    /// The next frame. `Error::Disconnected` when the sender goes away.
    pub fn next_frame(&mut self) -> Result<Frame, Error> {
        loop {
            match self.reader.step()? {
                Step::Frame(frame) => return Ok(frame),
                Step::Read(want) => self.fill(want)?,
            }
        }
    }

    /// Reads until the frame so far holds at least `want` bytes. On a timeout
    /// what arrived is kept for the next call.
    fn fill(&mut self, want: usize) -> Result<(), Error> {
        use std::io::Read;
        let partial = &mut self.reader.partial;
        while partial.len() < want {
            let have = partial.len();
            partial.resize(want, 0);
            let read = self.stream.read(&mut partial[have..]);
            partial.truncate(have + *read.as_ref().unwrap_or(&0));
            match read {
                Ok(0) => return Err(closed()),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    // Unix says WouldBlock when the read timeout is over, and
                    // TimedOut only of a sender that vanished. Windows says
                    // TimedOut of both, and with a timeout set the next read
                    // tells them apart.
                    let waited = e.kind() == std::io::ErrorKind::WouldBlock
                        || cfg!(windows)
                            && e.kind() == std::io::ErrorKind::TimedOut
                            && self.stream.read_timeout()?.is_some();
                    return Err(match waited {
                        true => Error::Io(e),
                        false => self.reader.lost(e),
                    });
                }
            }
        }
        Ok(())
    }

    /// Unblocks a `next_frame` waiting on another thread (it returns
    /// `Disconnected`).
    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    /// A handle that can [`shutdown`](Self::shutdown) this receiver from
    /// another thread.
    pub fn try_clone_stream(&self) -> Result<std::net::TcpStream, Error> {
        Ok(self.stream.try_clone()?)
    }
}

// ───────────────────────────── tokio ─────────────────────────────

/// Receiver on tokio.
#[cfg(feature = "tokio")]
pub struct Receiver {
    stream: tokio::net::TcpStream,
    target: String,
    reader: FrameReader,
}

#[cfg(feature = "tokio")]
impl Receiver {
    /// Connects to `target` (a `host:port` or a discovered source name) and
    /// subscribes per `options`. Name resolution runs on a blocking thread.
    pub async fn connect(target: &str, options: ReceiverOptions) -> Result<Self, Error> {
        use tokio::io::AsyncWriteExt;
        let name = target.to_string();
        let addr = tokio::task::spawn_blocking(move || resolve_target(&name, RESOLVE_TIMEOUT_MS))
            .await
            .map_err(|e| Error::NotFound(format!("resolving '{target}': {e}")))??;
        log::info!("OMT: connecting to '{target}' -> {addr}");
        let mut stream = tokio::net::TcpStream::connect(&addr).await.map_err(|e| {
            Error::Io(std::io::Error::new(
                e.kind(),
                format!("OMT connect {addr}: {e}"),
            ))
        })?;
        stream.set_nodelay(true).ok();
        peer_watch::notice_vanished(&stream)?;
        for frame in hello(&options) {
            stream.write_all(&frame).await?;
        }
        Ok(Self {
            stream,
            target: addr,
            reader: FrameReader::default(),
        })
    }

    pub fn address(&self) -> &str {
        &self.target
    }

    /// Tells the sender whether this receiver has its source on program /
    /// preview.
    pub async fn send_tally(&mut self, tally: Tally) -> Result<(), Error> {
        use tokio::io::AsyncWriteExt;
        self.stream
            .write_all(&metadata_frame(tally.to_xml()))
            .await?;
        Ok(())
    }

    pub fn statistics(&self) -> ReceiverStats {
        self.reader.learned.stats
    }

    pub fn sender_info(&self) -> Option<&SenderInfo> {
        self.reader.learned.sender_info.as_ref()
    }

    pub fn sender_tally(&self) -> Tally {
        self.reader.learned.sender_tally
    }

    /// Whether the connection ended because the sender vanished (its power,
    /// its cable, its Wi-Fi) without closing it, which is noticed 15 s after
    /// the last sign of it. A sender that only sends nothing stays connected.
    pub fn sender_vanished(&self) -> bool {
        self.reader.vanished
    }

    /// The next frame. `Error::Disconnected` when the sender goes away.
    ///
    /// Safe to cancel, as `tokio::time::timeout` or `select!` do: the bytes
    /// read so far are kept and the next call continues from them.
    pub async fn next_frame(&mut self) -> Result<Frame, Error> {
        use bytes::BufMut;
        use tokio::io::AsyncReadExt;
        loop {
            let want = match self.reader.step()? {
                Step::Frame(frame) => return Ok(frame),
                Step::Read(want) => want,
            };
            let partial = &mut self.reader.partial;
            while partial.len() < want {
                let missing = want - partial.len();
                partial.reserve(missing);
                match self.stream.read_buf(&mut partial.limit(missing)).await {
                    Ok(0) => return Err(closed()),
                    Ok(_) => {}
                    // (No read timeout here: a timed-out socket is a lost one.)
                    Err(e) => return Err(self.reader.lost(e)),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_frames_carry_no_null_and_zero_metadata_length() {
        let f = metadata_frame(commands::SUBSCRIBE_VIDEO);
        let h = FrameHeader::from_bytes(f[..FrameHeader::SIZE].try_into().unwrap()).unwrap();
        assert_eq!(h.frame_type, FrameType::Metadata);
        assert_eq!(h.metadata_length, 0);
        assert_eq!(h.data_length as usize, commands::SUBSCRIBE_VIDEO.len());
        assert_eq!(
            &f[FrameHeader::SIZE..],
            commands::SUBSCRIBE_VIDEO.as_bytes()
        );
    }

    #[test]
    fn hello_subscribes_then_asks_for_quality() {
        let frames = hello(&ReceiverOptions {
            quality: Some(Quality::Low),
            ..Default::default()
        });
        let text: Vec<_> = frames
            .iter()
            .map(|f| String::from_utf8_lossy(&f[FrameHeader::SIZE..]).to_string())
            .collect();
        assert_eq!(
            text,
            [
                commands::SUBSCRIBE_VIDEO,
                commands::SUBSCRIBE_AUDIO,
                r#"<OMTSettings Quality="Low" />"#
            ]
        );
    }

    #[test]
    fn a_video_frame_without_a_picture_is_skipped() {
        let read = |width, height, data: &[u8]| {
            let video = VideoHeader {
                codec: *b"VMX1",
                width,
                height,
                frame_rate_n: 30,
                frame_rate_d: 1,
                aspect_ratio: 16.0 / 9.0,
                flags: 0,
                color_space: 709,
            };
            let metadata = b"<M />";
            let header = FrameHeader {
                version: 1,
                frame_type: FrameType::Video,
                timestamp: 0,
                metadata_length: metadata.len() as u16,
                data_length: (VideoHeader::SIZE + data.len() + metadata.len()) as i32,
            };
            let mut reader = FrameReader::default();
            reader.partial = [&header.to_bytes(), &video.to_bytes()[..], data, metadata].concat();
            match reader.step().unwrap() {
                Step::Frame(Frame::Video(v)) => Some(v.data.to_vec()),
                Step::Frame(other) => panic!("{other:?}"),
                // Skipped: the reader wants the next header.
                Step::Read(want) => {
                    assert_eq!((want, reader.partial.len()), (FrameHeader::SIZE, 0));
                    None
                }
            }
        };
        assert_eq!(read(320, 180, &[1, 2]), Some(vec![1, 2]));
        assert_eq!(read(0, 180, &[1, 2]), None);
        assert_eq!(read(320, 0, &[1, 2]), None);
        assert_eq!(read(7680, 4320, &[1, 2]), Some(vec![1, 2]));
        assert_eq!(read(65_535, 65_535, &[1, 2]), None);
        assert_eq!(read(320, 180, &[]), None);
    }

    /// A listener that takes one connection and says nothing on it.
    fn quiet_sender() -> (String, std::thread::JoinHandle<std::net::TcpStream>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target = listener.local_addr().unwrap().to_string();
        let taken = std::thread::spawn(move || listener.accept().unwrap().0);
        (target, taken)
    }

    /// Both receivers have the system ask a quiet sender whether it is
    /// there. (That one which vanished is then noticed is the system's part.)
    #[test]
    fn a_blocking_receiver_notices_a_sender_that_vanished() {
        let (target, taken) = quiet_sender();
        let rx = BlockingReceiver::connect(&target, ReceiverOptions::default()).unwrap();
        assert!(peer_watch::is_watched(&rx.stream).unwrap());
        assert!(!rx.sender_vanished());
        drop(taken.join().unwrap());
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn an_async_receiver_notices_a_sender_that_vanished() {
        let (target, taken) = quiet_sender();
        let rx = Receiver::connect(&target, ReceiverOptions::default())
            .await
            .unwrap();
        assert!(peer_watch::is_watched(&rx.stream).unwrap());
        assert!(!rx.sender_vanished());
        drop(taken.join().unwrap());
    }

    #[test]
    fn a_lost_connection_says_whether_the_sender_vanished() {
        use std::io::ErrorKind;
        for (kind, vanished) in [
            (ErrorKind::TimedOut, true),
            (ErrorKind::HostUnreachable, true),
            (ErrorKind::ConnectionReset, false),
        ] {
            let mut reader = FrameReader::default();
            assert!(matches!(reader.lost(kind.into()), Error::Disconnected(_)));
            assert_eq!(reader.vanished, vanished, "{kind:?}");
        }
    }

    #[test]
    fn host_port_targets_skip_discovery() {
        assert_eq!(resolve_target("10.0.0.5:6960", 0).unwrap(), "10.0.0.5:6960");
        assert_eq!(
            resolve_target("[2001:db8::1]:6960", 0).unwrap(),
            "[2001:db8::1]:6960"
        );
    }
}

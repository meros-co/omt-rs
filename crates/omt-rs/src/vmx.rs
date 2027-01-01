//! FFI bindings to the VMX codec (vendored at `vendor/libvmx`, MIT license).
//! VMX is OMT's intra-frame video codec: 4:2:2(:4 with alpha), with NEON and
//! AVX2 paths. Compiled from source for every target by build.rs.

use std::os::raw::{c_int, c_uchar, c_void};

#[cfg(target_vendor = "apple")]
#[used]
static LINKED: &u8 = &crate::apple_link::REQUESTS;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VmxSize {
    pub width: c_int,
    pub height: c_int,
}

/// VMX_PROFILE values from vmxcodec.h.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmxProfile {
    Default = 0,
    Lq = 33,
    Sq = 66,
    Hq = 99,
    OmtLq = 133,
    OmtSq = 166,
    OmtHq = 199,
}

/// VMX_COLORSPACE values from vmxcodec.h.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum VmxColorSpace {
    /// The codec takes BT.709 from 720 lines on and BT.601 below.
    #[default]
    Undefined = 0,
    Bt601 = 601,
    Bt709 = 709,
}

/// From [`VideoHeader::color_space`](crate::protocol::VideoHeader::color_space).
impl From<i32> for VmxColorSpace {
    fn from(value: i32) -> Self {
        match value {
            601 => Self::Bt601,
            709 => Self::Bt709,
            _ => Self::Undefined,
        }
    }
}

/// The largest picture the codec takes (VMX_MAX_WIDTH and VMX_MAX_HEIGHT).
pub(crate) const MAX_SIZE: (i32, i32) = (7680, 4320);

/// VMX_ERR values from vmxcodec.h.
pub const VMX_ERR_OK: c_int = 0;

unsafe extern "C" {
    fn VMX_Create(dimensions: VmxSize, profile: c_int, color_space: c_int) -> *mut c_void;
    fn VMX_Destroy(instance: *mut c_void);
    fn VMX_LoadFrom(instance: *mut c_void, data: *mut c_uchar, data_len: c_int) -> c_int;
    fn VMX_SaveTo(instance: *mut c_void, dst: *mut c_uchar, max_len: c_int) -> c_int;
    fn VMX_DecodeBGRA(instance: *mut c_void, dst: *mut c_uchar, stride: c_int) -> c_int;
    fn VMX_DecodeBGRX(instance: *mut c_void, dst: *mut c_uchar, stride: c_int) -> c_int;
    fn VMX_DecodeUYVY(instance: *mut c_void, dst: *mut c_uchar, stride: c_int) -> c_int;
    fn VMX_DecodeUYVA(instance: *mut c_void, dst: *mut c_uchar, stride: c_int) -> c_int;
    fn VMX_EncodeRGBX(
        instance: *mut c_void,
        src: *mut c_uchar,
        stride: c_int,
        interlaced: c_int,
    ) -> c_int;
    fn VMX_EncodeRGBA(
        instance: *mut c_void,
        src: *mut c_uchar,
        stride: c_int,
        interlaced: c_int,
    ) -> c_int;
    fn VMX_EncodeBGRA(
        instance: *mut c_void,
        src: *mut c_uchar,
        stride: c_int,
        interlaced: c_int,
    ) -> c_int;
    fn VMX_EncodeUYVY(
        instance: *mut c_void,
        src: *mut c_uchar,
        stride: c_int,
        interlaced: c_int,
    ) -> c_int;
    fn VMX_EncodeUYVA(
        instance: *mut c_void,
        src: *mut c_uchar,
        stride: c_int,
        interlaced: c_int,
    ) -> c_int;
    fn VMX_EncodeNV12(
        instance: *mut c_void,
        y: *mut c_uchar,
        y_stride: c_int,
        uv: *mut c_uchar,
        uv_stride: c_int,
        interlaced: c_int,
    ) -> c_int;
    fn VMX_EncodeYV12(
        instance: *mut c_void,
        y: *mut c_uchar,
        y_stride: c_int,
        u: *mut c_uchar,
        u_stride: c_int,
        v: *mut c_uchar,
        v_stride: c_int,
        interlaced: c_int,
    ) -> c_int;
    fn VMX_SetQuality(instance: *mut c_void, q: c_int);
    fn VMX_SetThreads(instance: *mut c_void, num_threads: c_int);
}

/// Safe wrapper owning a VMX codec instance.
pub struct VmxInstance {
    ptr: *mut c_void,
}

// The VMX instance is only touched through &mut self.
unsafe impl Send for VmxInstance {}

impl VmxInstance {
    pub fn new(
        width: i32,
        height: i32,
        profile: VmxProfile,
        color_space: VmxColorSpace,
    ) -> Option<Self> {
        let ptr = unsafe {
            VMX_Create(
                VmxSize { width, height },
                profile as c_int,
                color_space as c_int,
            )
        };
        if ptr.is_null() {
            return None;
        }
        let mut inst = Self { ptr };
        // VMX hardcodes its thread count to 2 at ≤1080p (only 4K→8 and 8K→16
        // get more; see VMX_BITRATE_TABLE), leaving most of a modern device's
        // cores idle and capping real-time 1080p at well under 30 fps.
        //
        // But an application commonly runs a decoder and an encoder at once
        // (a receive-process-send pipeline), so giving each all cores
        // oversubscribes (measured: encode 8.5 ms alone → 45 ms when both use 8
        // threads on 8 cores). Use half the cores per instance so a concurrent
        // decode+encode pair sums to the core count; a lone encoder still gets
        // enough threads to stay well under a 33 ms/30 fps budget. Override
        // with `set_threads`.
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let threads = (cores / 2).clamp(2, 8) as i32;
        inst.set_threads(threads);
        log::info!("VMX {width}x{height} instance using {threads} threads ({cores} cores)");
        Some(inst)
    }

    pub fn set_quality(&mut self, q: i32) {
        unsafe { VMX_SetQuality(self.ptr, q) }
    }

    pub fn set_threads(&mut self, n: i32) {
        unsafe { VMX_SetThreads(self.ptr, n) }
    }

    /// Loads an encoded VMX frame into the instance for decoding.
    pub fn load_from(&mut self, data: &mut [u8]) -> Result<(), i32> {
        let err = unsafe { VMX_LoadFrom(self.ptr, data.as_mut_ptr(), data.len() as c_int) };
        if err == VMX_ERR_OK { Ok(()) } else { Err(err) }
    }

    /// Writes the encoded frame to `dst`, returning the number of bytes written.
    pub fn save_to(&mut self, dst: &mut [u8]) -> i32 {
        unsafe { VMX_SaveTo(self.ptr, dst.as_mut_ptr(), dst.len() as c_int) }
    }

    pub fn decode_bgra(&mut self, dst: &mut [u8], stride: i32) -> Result<(), i32> {
        let err = unsafe { VMX_DecodeBGRA(self.ptr, dst.as_mut_ptr(), stride) };
        if err == VMX_ERR_OK { Ok(()) } else { Err(err) }
    }

    pub fn decode_bgrx(&mut self, dst: &mut [u8], stride: i32) -> Result<(), i32> {
        let err = unsafe { VMX_DecodeBGRX(self.ptr, dst.as_mut_ptr(), stride) };
        if err == VMX_ERR_OK { Ok(()) } else { Err(err) }
    }

    pub fn decode_uyvy(&mut self, dst: &mut [u8], stride: i32) -> Result<(), i32> {
        let err = unsafe { VMX_DecodeUYVY(self.ptr, dst.as_mut_ptr(), stride) };
        if err == VMX_ERR_OK { Ok(()) } else { Err(err) }
    }

    pub fn decode_uyva(&mut self, dst: &mut [u8], stride: i32) -> Result<(), i32> {
        let err = unsafe { VMX_DecodeUYVA(self.ptr, dst.as_mut_ptr(), stride) };
        if err == VMX_ERR_OK { Ok(()) } else { Err(err) }
    }

    pub fn encode_bgra(&mut self, src: &mut [u8], stride: i32) -> Result<(), i32> {
        let err = unsafe { VMX_EncodeBGRA(self.ptr, src.as_mut_ptr(), stride, 0) };
        if err == VMX_ERR_OK { Ok(()) } else { Err(err) }
    }

    /// R, G, B and an unused byte per pixel; the picture is opaque.
    pub fn encode_rgbx(&mut self, src: &[u8], stride: i32) -> Result<(), i32> {
        // The codec only reads it.
        let err = unsafe { VMX_EncodeRGBX(self.ptr, src.as_ptr().cast_mut(), stride, 0) };
        if err == VMX_ERR_OK { Ok(()) } else { Err(err) }
    }

    /// R, G, B, A per pixel, with the alpha.
    pub fn encode_rgba(&mut self, src: &[u8], stride: i32) -> Result<(), i32> {
        // The codec only reads it.
        let err = unsafe { VMX_EncodeRGBA(self.ptr, src.as_ptr().cast_mut(), stride, 0) };
        if err == VMX_ERR_OK { Ok(()) } else { Err(err) }
    }

    pub fn encode_uyvy(&mut self, src: &mut [u8], stride: i32) -> Result<(), i32> {
        let err = unsafe { VMX_EncodeUYVY(self.ptr, src.as_mut_ptr(), stride, 0) };
        if err == VMX_ERR_OK { Ok(()) } else { Err(err) }
    }

    pub fn encode_uyva(&mut self, src: &mut [u8], stride: i32) -> Result<(), i32> {
        let err = unsafe { VMX_EncodeUYVA(self.ptr, src.as_mut_ptr(), stride, 0) };
        if err == VMX_ERR_OK { Ok(()) } else { Err(err) }
    }

    /// 4:2:0 with a Y plane and a half-height plane of interleaved U and V
    /// (NV12). The codec doubles each chroma row to its own 4:2:2.
    pub fn encode_nv12(
        &mut self,
        y: &[u8],
        y_stride: i32,
        uv: &[u8],
        uv_stride: i32,
    ) -> Result<(), i32> {
        // The codec only reads them.
        let err = unsafe {
            VMX_EncodeNV12(
                self.ptr,
                y.as_ptr().cast_mut(),
                y_stride,
                uv.as_ptr().cast_mut(),
                uv_stride,
                0,
            )
        };
        if err == VMX_ERR_OK { Ok(()) } else { Err(err) }
    }

    /// 4:2:0 with separate Y, U and V planes, U and V at half the width and
    /// height: I420, or YV12 with its planes given in Y, U, V order.
    pub fn encode_yuv420(
        &mut self,
        y: &[u8],
        y_stride: i32,
        u: &[u8],
        u_stride: i32,
        v: &[u8],
        v_stride: i32,
    ) -> Result<(), i32> {
        // The codec only reads them.
        let err = unsafe {
            VMX_EncodeYV12(
                self.ptr,
                y.as_ptr().cast_mut(),
                y_stride,
                u.as_ptr().cast_mut(),
                u_stride,
                v.as_ptr().cast_mut(),
                v_stride,
                0,
            )
        };
        if err == VMX_ERR_OK { Ok(()) } else { Err(err) }
    }
}

impl Drop for VmxInstance {
    fn drop(&mut self) {
        unsafe { VMX_Destroy(self.ptr) }
    }
}

/// Output layouts for [`VmxDecoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeFormat {
    /// 8-bit B, G, R, A per pixel; 4 bytes per pixel. For frames that have
    /// alpha; without it, that byte is leftovers of earlier frames.
    Bgra,
    /// B, G, R and 255 per pixel; 4 bytes per pixel.
    Bgrx,
    /// 4:2:2 U Y V Y; 2 bytes per pixel.
    Uyvy,
    /// UYVY then a full-resolution alpha plane; 3 bytes per pixel in total.
    Uyva,
}

impl DecodeFormat {
    /// Bytes for a `width` x `height` picture with tightly packed rows.
    pub fn frame_size(self, width: i32, height: i32) -> usize {
        self.buffer_size(self.stride(width), height)
    }

    /// Bytes for `height` rows of `stride` bytes (of the first plane; the
    /// alpha plane's have half of that).
    fn buffer_size(self, stride: i32, height: i32) -> usize {
        let first = stride.max(0) as usize * height.max(0) as usize;
        match self {
            Self::Bgra | Self::Bgrx | Self::Uyvy => first,
            Self::Uyva => first + first / 2,
        }
    }

    /// Bytes per row of the first plane, tightly packed.
    pub fn stride(self, width: i32) -> i32 {
        match self {
            Self::Bgra | Self::Bgrx => width.saturating_mul(4),
            Self::Uyvy | Self::Uyva => width.saturating_mul(2),
        }
    }
}

/// Decodes a stream of VMX frames, recreating its codec instance when the
/// picture size changes.
#[derive(Default)]
pub struct VmxDecoder {
    color_space: VmxColorSpace,
    instance: Option<(VmxInstance, i32, i32)>,
    scratch: Vec<u8>,
}

impl VmxDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// The color space of the following frames, which their header names
    /// (`header.color_space.into()`). It matters for BGRA and BGRX only: the
    /// other formats come out as they were sent.
    pub fn set_color_space(&mut self, color_space: VmxColorSpace) {
        if self.color_space != color_space {
            self.color_space = color_space;
            self.instance = None;
        }
    }

    /// Decodes one `width` x `height` VMX frame into `dst` (row stride
    /// `stride` bytes for the first plane). `dst` has room for whole rows.
    pub fn decode(
        &mut self,
        vmx: &[u8],
        width: i32,
        height: i32,
        format: DecodeFormat,
        dst: &mut [u8],
        stride: i32,
    ) -> Result<(), crate::Error> {
        let codec = |what: &str, e: i32| crate::Error::Codec(format!("VMX {what} failed ({e})"));
        if stride < format.stride(width) || dst.len() < format.buffer_size(stride, height) {
            return Err(crate::Error::Codec(format!(
                "output buffer too small for {width}x{height}"
            )));
        }
        if !matches!(&self.instance, Some((_, w, h)) if *w == width && *h == height) {
            let inst =
                VmxInstance::new(width, height, VmxProfile::Default, self.color_space)
                    .ok_or_else(|| crate::Error::Codec("VMX_Create failed".into()))?;
            self.instance = Some((inst, width, height));
        }
        let (inst, _, _) = self.instance.as_mut().unwrap();
        // VMX_LoadFrom wants a mutable buffer.
        self.scratch.clear();
        self.scratch.extend_from_slice(vmx);
        inst.load_from(&mut self.scratch)
            .map_err(|e| codec("load", e))?;
        match format {
            DecodeFormat::Bgra => inst.decode_bgra(dst, stride),
            DecodeFormat::Bgrx => inst.decode_bgrx(dst, stride),
            DecodeFormat::Uyvy => inst.decode_uyvy(dst, stride),
            DecodeFormat::Uyva => inst.decode_uyva(dst, stride),
        }
        .map_err(|e| codec("decode", e))
    }
}

/// Phase 0 smoke test: create and destroy a 1080p OMT-HQ codec instance.
pub fn probe() -> String {
    match VmxInstance::new(1920, 1080, VmxProfile::OmtHq, VmxColorSpace::Bt709) {
        Some(_instance) => "VMX 1080p instance OK ✓".to_string(),
        None => "VMX_Create returned null".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: i32 = 256;
    const H: i32 = 128;
    const STRIDE: i32 = W * 4;

    /// A smooth BGRA gradient. Smooth on purpose: VMX is a lossy intra-frame
    /// DCT codec with 4:2:2 chroma, so a high-frequency pattern would be
    /// testing the quantizer rather than the round trip.
    fn gradient() -> Vec<u8> {
        let mut src = vec![0u8; (W * H * 4) as usize];
        for y in 0..H {
            for x in 0..W {
                let i = ((y * STRIDE) + x * 4) as usize;
                src[i] = (x / 2) as u8; // B
                src[i + 1] = (y) as u8; // G
                src[i + 2] = 128; // R
                src[i + 3] = 255; // A
            }
        }
        src
    }

    fn instance() -> VmxInstance {
        VmxInstance::new(W, H, VmxProfile::OmtHq, VmxColorSpace::Bt709)
            .expect("VMX_Create returned null")
    }

    /// Encode then decode a frame through the vendored codec. This is the only
    /// test that exercises the C++ side directly, so it is also the guard for
    /// the VMX_API linkage asymmetry patched in vendor/libvmx (see VENDORED.md):
    /// a C++-mangled entry point fails the link before this ever runs.
    #[test]
    fn bgra_round_trip_preserves_the_image() {
        let mut src = gradient();
        let mut enc = instance();
        enc.encode_bgra(&mut src, STRIDE)
            .expect("encode_bgra failed");

        let mut packet = vec![0u8; (W * H * 4) as usize];
        let n = enc.save_to(&mut packet);
        assert!(n > 0, "save_to wrote {n} bytes");
        assert!(
            n < W * H * 4,
            "encoded {n} bytes is no smaller than the {} byte source",
            W * H * 4
        );

        let mut dec = instance();
        dec.load_from(&mut packet[..n as usize])
            .expect("load_from failed");
        let mut out = vec![0u8; (W * H * 4) as usize];
        dec.decode_bgra(&mut out, STRIDE)
            .expect("decode_bgra failed");

        // Mean absolute error over the colour channels. Alpha is deliberately
        // excluded: encode_bgra feeds a 4:2:2 (no-alpha) profile, so what the
        // decoder puts in that byte is not part of the contract.
        let mut sum = 0u64;
        let mut count = 0u64;
        for px in 0..(W * H) as usize {
            for ch in 0..3 {
                let a = src[px * 4 + ch] as i32;
                let b = out[px * 4 + ch] as i32;
                sum += a.abs_diff(b) as u64;
                count += 1;
            }
        }
        let mae = sum as f64 / count as f64;
        assert!(mae < 3.0, "mean absolute error {mae:.2} is too high for HQ");
    }

    /// Red first or blue first: the encoder makes the same frame, at sizes with
    /// and without padded rows, progressive and interlaced.
    #[test]
    fn red_first_is_encoded_like_the_same_picture_with_blue_first() {
        for (w, h) in [
            (1920, 1080),
            (3840, 2160),
            (720, 486),
            (854, 480),
            (1366, 768),
        ] {
            let mut random = Random(w as u64);
            let rgbx: Vec<u8> = (0..w * h)
                .flat_map(|n| {
                    let noise = random.next() as u8 & 31;
                    let (x, y) = (n % w, n / w);
                    [(x / 8) as u8, (y / 5) as u8 ^ noise, (x ^ y) as u8, noise]
                })
                .collect();
            let mut bgrx: Vec<u8> = rgbx
                .chunks_exact(4)
                .flat_map(|p| [p[2], p[1], p[0], p[3]])
                .collect();
            let layouts: [[Encode; 2]; 2] = [
                [VMX_EncodeRGBX, VMX_EncodeBGRX],
                [VMX_EncodeRGBA, VMX_EncodeBGRA],
            ];
            for color_space in [VmxColorSpace::Bt709, VmxColorSpace::Bt601] {
                for (interlaced, alpha) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let [one, other] = [(0, rgbx.as_ptr().cast_mut()), (1, bgrx.as_mut_ptr())].map(|(n, src)| {
                        let (w, h) = (w as i32, h as i32);
                        let mut vmx = VmxInstance::new(w, h, VmxProfile::OmtSq, color_space).unwrap();
                        let encode = layouts[alpha][n];
                        assert_eq!(unsafe { encode(vmx.ptr, src, w * 4, interlaced) }, VMX_ERR_OK);
                        saved(&mut vmx, (w as usize, h as usize))
                    });
                    assert!(one == other, "{w}x{h} {color_space:?} interlaced {interlaced} alpha {alpha}");
                }
            }
        }
    }

    // The layouts and pictures the wrapper doesn't offer, which share its code.
    type Encode = unsafe extern "C" fn(*mut c_void, *mut c_uchar, c_int, c_int) -> c_int;

    unsafe extern "C" {
        fn VMX_DecodeYUY2(instance: *mut c_void, dst: *mut c_uchar, stride: c_int) -> c_int;
        fn VMX_DecodeP216(instance: *mut c_void, dst: *mut c_uchar, stride: c_int) -> c_int;
        fn VMX_DecodePA16(instance: *mut c_void, dst: *mut c_uchar, stride: c_int) -> c_int;
        fn VMX_EncodeBGRX(i: *mut c_void, src: *mut c_uchar, stride: c_int, il: c_int) -> c_int;
        fn VMX_EncodeYUY2(i: *mut c_void, src: *mut c_uchar, stride: c_int, il: c_int) -> c_int;
        fn VMX_EncodeP216(i: *mut c_void, src: *mut c_uchar, stride: c_int, il: c_int) -> c_int;
        fn VMX_EncodePA16(i: *mut c_void, src: *mut c_uchar, stride: c_int, il: c_int) -> c_int;
    }

    /// The codec's two paths: the one this processor gets, and on x86-64 also
    /// the one for processors without AVX2. Which one runs is the first field
    /// of VMX_INSTANCE.
    const PATHS: &[bool] = if cfg!(target_arch = "x86_64") {
        &[true, false]
    } else {
        &[true]
    };

    fn codec((w, h): (usize, usize), profile: VmxProfile, avx2: bool) -> VmxInstance {
        let vmx = VmxInstance::new(w as i32, h as i32, profile, VmxColorSpace::Undefined)
            .expect("VMX_Create");
        if !avx2 {
            unsafe { *vmx.ptr.cast::<c_int>() = 0 };
        }
        vmx
    }

    /// The heights the codec takes interlaced pictures at.
    const INTERLACED: [usize; 3] = [480, 576, 1080];

    /// What the encoder takes.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Source {
        Bgra,
        Bgrx,
        Uyvy,
        Uyva,
        Yuy2,
        Nv12,
        Yv12,
        P216,
        Pa16,
    }

    impl Source {
        const ALL: [Self; 9] = [
            Self::Bgra,
            Self::Bgrx,
            Self::Uyvy,
            Self::Uyva,
            Self::Yuy2,
            Self::Nv12,
            Self::Yv12,
            Self::P216,
            Self::Pa16,
        ];

        /// Bytes per row and rows of each plane.
        fn planes(self, w: usize, h: usize) -> Vec<(usize, usize)> {
            match self {
                Self::Bgra | Self::Bgrx => vec![(w * 4, h)],
                Self::Uyvy | Self::Yuy2 => vec![(w * 2, h)],
                Self::Uyva => vec![(w * 2, h), (w, h)],
                Self::Nv12 => vec![(w, h), (w, h / 2)],
                Self::Yv12 => vec![(w, h), (w / 2, h / 2), (w / 2, h / 2)],
                Self::P216 => vec![(w * 2, h); 2],
                Self::Pa16 => vec![(w * 2, h); 3],
            }
        }

        /// The byte at `at` in a row of a plane of the smooth picture.
        fn byte(self, plane: usize, at: usize, row: usize, interlaced: bool) -> u8 {
            // The picture's row that a row of a 4:2:0 chroma plane is for.
            let half = match interlaced {
                false => row * 2,
                true => row / 2 * 4 + row % 2,
            };
            let px = |x, y| smooth(x, y, interlaced);
            let uv = |x: usize, y| px(x * 2, y)[1 + x % 2];
            match (self, plane) {
                (Self::Bgra | Self::Bgrx, _) => px(at / 4, row)[at % 4],
                (Self::Uyvy | Self::Uyva, 0) if at % 2 == 1 => px(at / 2, row)[0],
                (Self::Uyvy | Self::Uyva, 0) => px(at / 2, row)[1 + at / 2 % 2],
                (Self::Uyva, _) => px(at, row)[3],
                (Self::Yuy2, _) if at % 2 == 0 => px(at / 2, row)[0],
                (Self::Yuy2, _) => px(at / 2, row)[1 + at / 2 % 2],
                (Self::Nv12 | Self::Yv12, 0) => px(at, row)[0],
                (Self::Nv12, _) => uv(at, half),
                (Self::Yv12, n) => px(at * 2, half)[n],
                (Self::P216 | Self::Pa16, _) if at % 2 == 0 => 0,
                (Self::P216 | Self::Pa16, 0) => px(at / 2, row)[0],
                (Self::P216 | Self::Pa16, 1) => uv(at / 2, row),
                (Self::Pa16, _) => px(at / 2, row)[3],
                other => unreachable!("{other:?}"),
            }
        }

        /// The planes with rows as wide as the picture.
        fn smooth(self, (w, h): (usize, usize), interlaced: bool) -> Vec<Vec<u8>> {
            let planes = self.planes(w, h).into_iter().enumerate();
            planes
                .map(|(plane, (row, rows))| {
                    let at = (0..rows).flat_map(|y| (0..row).map(move |x| (x, y)));
                    at.map(|(x, y)| self.byte(plane, x, y, interlaced)).collect()
                })
                .collect()
        }

        /// The frame of these planes in memory with rows for `aligned` pixels,
        /// the padding noise. Every buffer has exactly the size it needs.
        fn encode(
            self,
            vmx: &mut VmxInstance,
            planes: &[Vec<u8>],
            (w, h): (usize, usize),
            aligned: usize,
            interlaced: bool,
        ) -> Vec<u8> {
            let mut random = Random(7);
            let rows = self.planes(w, h);
            let strides: Vec<usize> = self.planes(aligned, h).iter().map(|p| p.0).collect();
            let mut padded: Vec<Vec<u8>> = Vec::new();
            for ((plane, (row, _)), stride) in planes.iter().zip(&rows).zip(&strides) {
                let mut out = Vec::new();
                for line in plane.chunks(*row) {
                    out.extend_from_slice(line);
                    while out.len() % stride != 0 {
                        out.push(random.next() as u8);
                    }
                }
                padded.push(out);
            }
            let (il, vmx_ptr) = (interlaced as c_int, vmx.ptr);
            let stride = |n: usize| strides[n] as c_int;
            let one = |encode: Encode| {
                let mut px = padded.concat();
                unsafe { encode(vmx_ptr, px.as_mut_ptr(), stride(0), il) }
            };
            let result = match self {
                Self::Bgra => one(VMX_EncodeBGRA),
                Self::Bgrx => one(VMX_EncodeBGRX),
                Self::Uyvy => one(VMX_EncodeUYVY),
                Self::Uyva => one(VMX_EncodeUYVA),
                Self::Yuy2 => one(VMX_EncodeYUY2),
                Self::P216 => one(VMX_EncodeP216),
                Self::Pa16 => one(VMX_EncodePA16),
                Self::Nv12 => {
                    let [y, uv] = padded.each_mut_ptr();
                    unsafe { VMX_EncodeNV12(vmx_ptr, y, stride(0), uv, stride(1), il) }
                }
                Self::Yv12 => {
                    let [y, u, v] = padded.each_mut_ptr();
                    unsafe {
                        VMX_EncodeYV12(
                            vmx_ptr,
                            y,
                            stride(0),
                            u,
                            stride(1),
                            v,
                            stride(2),
                            il,
                        )
                    }
                }
            };
            assert_eq!(result, VMX_ERR_OK, "{self:?} {w}x{h}");
            saved(vmx, (w, h))
        }
    }

    trait EachMutPtr {
        fn each_mut_ptr<const N: usize>(&mut self) -> [*mut u8; N];
    }

    impl EachMutPtr for Vec<Vec<u8>> {
        fn each_mut_ptr<const N: usize>(&mut self) -> [*mut u8; N] {
            assert_eq!(self.len(), N);
            std::array::from_fn(|n| self[n].as_mut_ptr())
        }
    }

    fn saved(vmx: &mut VmxInstance, (w, h): (usize, usize)) -> Vec<u8> {
        let mut packet = vec![0u8; w * h * 8 + 4096];
        let n = vmx.save_to(&mut packet);
        assert!(n > 0, "{w}x{h}: nothing encoded");
        packet.truncate(n as usize);
        packet
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Layout {
        Bgra,
        Bgrx,
        Uyvy,
        Uyva,
        Yuy2,
        P216,
        Pa16,
    }

    impl Layout {
        const ALL: [Self; 7] = [
            Self::Bgra,
            Self::Bgrx,
            Self::Uyvy,
            Self::Uyva,
            Self::Yuy2,
            Self::P216,
            Self::Pa16,
        ];

        fn is_rgb(self) -> bool {
            matches!(self, Self::Bgra | Self::Bgrx)
        }

        /// Bytes per row of the first plane, without padding.
        fn row(self, w: usize) -> usize {
            if self.is_rgb() { w * 4 } else { w * 2 }
        }

        /// Bytes for rows of `stride`, the last one of each plane included.
        fn size(self, stride: usize, h: usize) -> usize {
            match self {
                Self::Bgra | Self::Bgrx | Self::Uyvy | Self::Yuy2 => stride * h,
                Self::Uyva => stride * h + stride / 2 * h,
                Self::P216 => stride * h * 2,
                Self::Pa16 => stride * h * 3,
            }
        }

        fn decode(self, vmx: &mut VmxInstance, dst: *mut u8, stride: usize) -> c_int {
            let decode = match self {
                Self::Bgra => VMX_DecodeBGRA,
                Self::Bgrx => VMX_DecodeBGRX,
                Self::Uyvy => VMX_DecodeUYVY,
                Self::Uyva => VMX_DecodeUYVA,
                Self::Yuy2 => VMX_DecodeYUY2,
                Self::P216 => VMX_DecodeP216,
                Self::Pa16 => VMX_DecodePA16,
            };
            unsafe { decode(vmx.ptr, dst, stride as c_int) }
        }

        /// Luma, and alpha where there is one, of a pixel; not for BGRA.
        fn luma_alpha(self, px: &[u8], stride: usize, h: usize, x: usize, y: usize) -> (u8, Option<u8>) {
            let row = y * stride;
            match self {
                Self::Bgra | Self::Bgrx => unreachable!(),
                Self::Uyvy => (px[row + x * 2 + 1], None),
                Self::Uyva => (
                    px[row + x * 2 + 1],
                    Some(px[stride * h + y * (stride / 2) + x]),
                ),
                Self::Yuy2 => (px[row + x * 2], None),
                Self::P216 => (px[row + x * 2 + 1], None),
                Self::Pa16 => (
                    px[row + x * 2 + 1],
                    Some(px[stride * h * 2 + row + x * 2 + 1]),
                ),
            }
        }

        /// The chroma of a pixel's pair; not for BGRA.
        fn chroma(self, px: &[u8], stride: usize, h: usize, x: usize, y: usize) -> (u8, u8) {
            let at = y * stride + x / 2 * 4;
            match self {
                Self::Bgra | Self::Bgrx => unreachable!(),
                Self::Uyvy | Self::Uyva => (px[at], px[at + 2]),
                Self::Yuy2 => (px[at + 1], px[at + 3]),
                Self::P216 | Self::Pa16 => (px[stride * h + at + 1], px[stride * h + at + 3]),
            }
        }
    }

    /// Memory around a picture that nobody may write to.
    const GUARD: usize = 1 << 16;

    /// Decodes into a buffer of exactly the picture's size, and fails when the
    /// memory around it changed.
    fn decode_guarded(
        vmx: &mut VmxInstance,
        layout: Layout,
        (w, h): (usize, usize),
        stride: usize,
    ) -> Vec<u8> {
        let size = layout.size(stride, h);
        let mut buf = vec![0xA5u8; size + 2 * GUARD];
        assert_eq!(
            layout.decode(vmx, buf[GUARD..].as_mut_ptr(), stride),
            VMX_ERR_OK
        );
        let written = |part: &[u8]| part.iter().filter(|b| **b != 0xA5).count();
        assert_eq!(
            (written(&buf[..GUARD]), written(&buf[GUARD + size..])),
            (0, 0),
            "{layout:?} {w}x{h}, stride {stride}: bytes written before and after the picture"
        );
        // An allocation of its own too, for the address sanitizer.
        let mut own = vec![0u8; size];
        layout.decode(vmx, own.as_mut_ptr(), stride);
        buf[GUARD..GUARD + size].to_vec()
    }

    /// Luma, U, V and alpha of the smooth test picture. The two fields of an
    /// interlaced one differ, so that swapped rows show.
    fn smooth(x: usize, y: usize, interlaced: bool) -> [u8; 4] {
        let lower = if interlaced { y % 2 * 30 } else { 0 };
        // Starts over where a block does, also in a field.
        let y = y % 160;
        [
            (20 + x / 4 + y + lower) as u8,
            (90 + y / 2 - lower) as u8,
            (170 - y / 2 - lower) as u8,
            (200 + lower) as u8,
        ]
    }

    /// The smooth picture as UYVA with rows of `stride`; the padding is noise.
    fn smooth_uyva(w: usize, h: usize, stride: usize) -> Vec<u8> {
        let mut px = vec![0u8; stride * h + stride / 2 * h];
        let mut random = Random(7);
        px.iter_mut().for_each(|b| *b = random.next() as u8);
        for y in 0..h {
            for x in 0..w {
                let [luma, u, v, a] = smooth(x, y, false);
                px[y * stride + x * 2] = if x % 2 == 0 { u } else { v };
                px[y * stride + x * 2 + 1] = luma;
                px[stride * h + y * (stride / 2) + x] = a;
            }
        }
        px
    }

    fn encoded_uyva(px: &mut [u8], (w, h): (usize, usize), stride: usize) -> Vec<u8> {
        let mut enc = codec((w, h), VmxProfile::OmtHq, true);
        enc.encode_uyva(px, stride as i32).expect("encode");
        saved(&mut enc, (w, h))
    }

    /// The decoded picture of `source`, whose rows are `stride` bytes long.
    fn assert_smooth(
        source: Source,
        layout: Layout,
        px: &[u8],
        (w, h): (usize, usize),
        stride: usize,
        interlaced: bool,
    ) {
        // Every row, but not every pixel of a tall one.
        let step = if h > 200 { 7 } else { 1 };
        for y in 0..h {
            for x in (0..w).step_by(step).chain([w - 1]) {
                // The codec fills up the last blocks of a width that isn't a
                // multiple of 8 (16 for the chroma), which shows in them.
                let whole = x < w / 16 * 16;
                // An error in the chroma is twice as large in blue.
                let fine = if layout.is_rgb() { 12 } else { 6 };
                let near = |a: u8, b: u8| a.abs_diff(b) <= if whole { fine } else { 48 };
                let want = smooth(x, y, interlaced);
                let alpha_ok = |a: u8| match layout {
                    Layout::Bgrx => a == 255,
                    _ => near(a, want[3]),
                };
                let got = if layout.is_rgb() {
                    let at = y * stride + x * 4;
                    [px[at], px[at + 1], px[at + 2], px[at + 3]]
                } else {
                    let (luma, alpha) = layout.luma_alpha(px, stride, h, x, y);
                    let (u, v) = layout.chroma(px, stride, h, x, y);
                    [luma, u, v, alpha.unwrap_or(want[3])]
                };
                // The same colors come out only in the layout they went in.
                let rgb = matches!(source, Source::Bgra | Source::Bgrx);
                let colors = layout.is_rgb() == rgb;
                let ok = alpha_ok(got[3])
                    && (!colors || (0..3).all(|c| near(got[c], want[c])));
                assert!(
                    ok,
                    "{source:?} to {layout:?}, {w}x{h}, interlaced {interlaced}, stride {stride}: \
                     {got:?} at {x},{y}, not {want:?}"
                );
            }
        }
    }

    /// Every even width, at the heights for interlaced pictures too.
    fn sizes() -> impl Iterator<Item = (usize, usize, bool)> {
        (16..=162).step_by(2).flat_map(|w| {
            let progressive = (w, [16, 18, 34, 48][w / 2 % 4], false);
            [progressive].into_iter().chain(INTERLACED.map(|h| (w, h, true)))
        })
    }

    /// Rows as wide as the picture, with padding, and as much padding as the
    /// codec's own rows have (up to a multiple of 32 or 64 pixels).
    fn rows(w: usize) -> [usize; 4] {
        [w, w.next_multiple_of(32), w.next_multiple_of(64), w + 64]
    }

    /// The picture is right at every width, with every padding, and nothing
    /// beside it is touched.
    #[test]
    fn every_width_and_stride_decodes_inside_its_buffer() {
        for (w, h, interlaced) in sizes() {
            let source = Source::Uyva;
            let planes = source.smooth((w, h), interlaced);
            let mut enc = codec((w, h), VmxProfile::OmtHq, true);
            let mut packet = source.encode(&mut enc, &planes, (w, h), w, interlaced);
            for &avx2 in PATHS {
                let mut dec = codec((w, h), VmxProfile::Default, avx2);
                dec.load_from(&mut packet).expect("load");
                for layout in Layout::ALL {
                    for aligned in rows(w) {
                        let stride = layout.row(aligned);
                        let px = decode_guarded(&mut dec, layout, (w, h), stride);
                        assert_smooth(source, layout, &px, (w, h), stride, interlaced);
                    }
                }
            }
        }
    }

    /// The same for the encoder, from every kind of picture: padding beside it
    /// never gets in, and neither do the rows of a slice that another thread
    /// is encoding.
    #[test]
    fn every_width_and_stride_encodes_the_same_picture() {
        // The two threads and more slices make it likely that they meet.
        let sizes = sizes().map(|(w, h, il)| (w, if il { h } else { 162 }, il));
        for (w, h, interlaced) in sizes {
            for source in Source::ALL {
                let planes = source.smooth((w, h), interlaced);
                for &avx2 in PATHS {
                    let encoded = |aligned| {
                        let mut enc = codec((w, h), VmxProfile::OmtHq, avx2);
                        source.encode(&mut enc, &planes, (w, h), aligned, interlaced)
                    };
                    let mut tight = encoded(w);
                    assert_eq!(is_interlaced(&tight), interlaced, "{source:?} {w}x{h}");
                    for aligned in rows(w) {
                        assert!(
                            encoded(aligned) == tight,
                            "{source:?} {w}x{h}, interlaced {interlaced}, AVX2 {avx2}: \
                             another frame with rows of {aligned} pixels"
                        );
                    }
                    let layout = match source {
                        Source::Bgra => Layout::Bgra,
                        Source::Bgrx => Layout::Bgrx,
                        Source::Uyva => Layout::Uyva,
                        Source::Pa16 => Layout::Pa16,
                        _ => Layout::Uyvy,
                    };
                    let mut dec = codec((w, h), VmxProfile::Default, avx2);
                    dec.load_from(&mut tight).expect("load");
                    let px = decode_guarded(&mut dec, layout, (w, h), layout.row(w));
                    assert_smooth(source, layout, &px, (w, h), layout.row(w), interlaced);
                }
            }
        }
    }

    fn is_interlaced(packet: &[u8]) -> bool {
        packet[if packet[0] == 3 { 2 } else { 0 }] == 2
    }

    /// xorshift: the same damage on every run.
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Where each stream of an encoded frame starts and how long it is: the DC
    /// streams of all slices, then the AC streams.
    fn streams(packet: &[u8]) -> Vec<(usize, usize)> {
        let mut at = if packet[0] == 3 { 5 } else { 3 };
        let mut found = Vec::new();
        while at < packet.len() {
            let len = u32::from_le_bytes(packet[at..at + 4].try_into().unwrap()) as usize;
            found.push((at + 4, len));
            at += 4 + len;
        }
        assert_eq!(at, packet.len());
        found
    }

    /// Frames that were damaged or cut off on the way: loading fails, or some
    /// picture comes out, and no memory but the picture's is touched. The
    /// address sanitizer (scripts/test-codec-asan.sh) sees reads as well.
    #[test]
    fn damaged_frames_stay_inside_their_buffers() {
        let mut random = Random(0x9E37_79B9_7F4A_7C15);
        for (w, h) in [(16, 16), (64, 32), (98, 34), (160, 48), (720, 480)] {
            let mut px: Vec<u8> = (0..w * h * 3).map(|_| random.next() as u8).collect();
            let whole = encoded_uyva(&mut px, (w, h), w * 2);
            let parts = streams(&whole);
            let decoder = |avx2: &bool| codec((w, h), VmxProfile::Default, *avx2);
            let mut decoders: Vec<_> = PATHS.iter().map(decoder).collect();
            let mut loaded = 0;
            for n in 0..if w == 720 { 120 } else { 800 } {
                let dec = &mut decoders[n / 6 % PATHS.len()];
                let mut packet = whole.clone();
                match n % 6 {
                    // Cut off.
                    0 => packet.truncate(random.below(whole.len())),
                    // Single bits and bytes.
                    1 | 2 => {
                        for _ in 0..1 + random.below(40) {
                            let at = random.below(packet.len());
                            packet[at] ^= 1 << random.below(8);
                        }
                    }
                    // Whole streams of the same bits, the lengths intact.
                    3 => {
                        let fill = [0x00, 0xFF, 0x55, 0x80][random.below(4)];
                        for (at, len) in &parts {
                            packet[*at..at + len].fill(fill);
                        }
                    }
                    // Streams of noise.
                    4 => {
                        for (at, len) in &parts {
                            for b in &mut packet[*at..at + len] {
                                *b = random.next() as u8;
                            }
                        }
                    }
                    // Streams as long as the codec takes, or shorter.
                    _ => {
                        let head = parts[0].0 - 4;
                        packet.truncate(head);
                        let fill = [0x00, 0xFF, 0x01][random.below(3)];
                        for i in 0..parts.len() {
                            let slot = w.next_multiple_of(8) * 16;
                            let max = if i < parts.len() / 2 {
                                slot * 2
                            } else if random.below(2) == 0 {
                                slot * 4
                            } else {
                                slot * 4 - slot * 4 / 8
                            };
                            let len = [max, max, random.below(max)][random.below(3)];
                            packet.extend((len as u32).to_le_bytes());
                            packet.resize(packet.len() + len, fill);
                        }
                    }
                }
                if dec.load_from(&mut packet).is_err() {
                    continue;
                }
                loaded += 1;
                for layout in Layout::ALL {
                    decode_guarded(dec, layout, (w, h), layout.row(w));
                }
            }
            assert!(loaded > 20, "{w}x{h}: only {loaded} frames got that far");
        }
    }

    /// Whatever size and stride a caller asks for, a buffer that is too small
    /// for it is refused.
    #[test]
    fn a_buffer_too_small_for_its_stride_is_refused() {
        let (w, h) = (64, 32);
        let packet = encoded_uyva(&mut smooth_uyva(w, h, w * 2), (w, h), w * 2);
        let (w, h) = (w as i32, h as i32);
        let mut dec = VmxDecoder::new();
        for format in [
            DecodeFormat::Bgra,
            DecodeFormat::Bgrx,
            DecodeFormat::Uyvy,
            DecodeFormat::Uyva,
        ] {
            let tight = format.stride(w);
            let mut dst = vec![0u8; format.frame_size(w, h)];
            let mut decode = |stride, dst: &mut [u8]| dec.decode(&packet, w, h, format, dst, stride);
            assert!(decode(tight, &mut dst).is_ok(), "{format:?}");
            assert!(decode(tight + 2, &mut dst).is_err(), "{format:?}: padded");
            assert!(decode(tight - 2, &mut dst).is_err(), "{format:?}: narrow");
            let short = dst.len() - 1;
            assert!(decode(tight, &mut dst[..short]).is_err(), "{format:?}: short");
        }
        assert_eq!(DecodeFormat::Bgra.frame_size(7680, 4320), 7680 * 4320 * 4);
        assert_eq!(
            DecodeFormat::Uyvy.frame_size(65_535, 65_535),
            65_535 * 65_535 * 2
        );
    }

    /// A picture without alpha is opaque in every pixel, whatever alpha the
    /// decoder's last picture had.
    #[test]
    fn a_picture_without_alpha_is_opaque_after_one_with_alpha() {
        for (w, h, interlaced) in sizes() {
            let frame = |source: Source, alpha: Option<u8>| {
                let mut planes = source.smooth((w, h), interlaced);
                if let Some(alpha) = alpha {
                    planes[1].fill(alpha);
                }
                let mut enc = codec((w, h), VmxProfile::OmtHq, true);
                source.encode(&mut enc, &planes, (w, h), w, interlaced)
            };
            let mut clear = frame(Source::Uyva, Some(0));
            let mut without = frame(Source::Uyvy, None);
            for &avx2 in PATHS {
                let mut dec = codec((w, h), VmxProfile::Default, avx2);
                let stride = w * 4;
                dec.load_from(&mut clear).expect("load");
                decode_guarded(&mut dec, Layout::Bgra, (w, h), stride);
                dec.load_from(&mut without).expect("load");
                let px = decode_guarded(&mut dec, Layout::Bgrx, (w, h), stride);
                let wrong = px.chunks(4).position(|p| p[3] != 255);
                assert_eq!(
                    wrong.map(|n| (n / w, px[n * 4 + 3])),
                    None,
                    "{w}x{h}, interlaced {interlaced}, AVX2 {avx2}: first wrong row and its alpha"
                );
            }
        }
    }

    /// A picture below HD in either color space has the right colors when the
    /// decoder is told which one it is.
    #[test]
    fn the_declared_color_space_gives_the_right_colors() {
        let (w, h) = (64, 32);
        let color = [40u8, 200, 90, 255];
        for color_space in [VmxColorSpace::Bt601, VmxColorSpace::Bt709] {
            let mut enc = VmxInstance::new(w, h, VmxProfile::OmtHq, color_space).unwrap();
            let mut px = color.repeat((w * h) as usize);
            enc.encode_bgra(&mut px, w * 4).expect("encode");
            let packet = saved(&mut enc, (w as usize, h as usize));
            let mut dec = VmxDecoder::new();
            dec.set_color_space((color_space as i32).into());
            for format in [DecodeFormat::Bgra, DecodeFormat::Bgrx] {
                let mut dst = vec![0u8; format.frame_size(w, h)];
                dec.decode(&packet, w, h, format, &mut dst, w * 4).expect("decode");
                let right = |px: &[u8]| (0..3).all(|c| px[c].abs_diff(color[c]) <= 3);
                assert!(
                    dst.chunks(4).all(right),
                    "{color_space:?} {format:?}: {:?}, not {color:?}",
                    &dst[..4]
                );
            }
        }
    }

    /// Encoded frames and decoded pictures of the path for processors without
    /// AVX2, from and to every format, as two numbers: of the pictures (or
    /// fields) that end with a whole row of blocks, and of the others. Apart
    /// from the alpha of BGRX rows that `VMX_DecodeBGRX` used to miss and from
    /// the rows below a picture, they are those from when that path still
    /// counted zeros with lzcnt.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_path_without_avx2_gives_the_same_frames_and_pictures() {
        let mut hashes = [0xCBF2_9CE4_8422_2325u64; 2];
        let add = |hash: &mut u64, bytes: &[u8]| {
            for b in bytes.chunks(8) {
                let mut word = [0; 8];
                word[..b.len()].copy_from_slice(b);
                *hash = (*hash ^ u64::from_le_bytes(word))
                    .wrapping_mul(0x0100_0000_01B3)
                    .rotate_left(29);
            }
        };
        let mut random = Random(11);
        let large = [(720, 480, true), (720, 576, false), (1280, 720, false)];
        // One height of the three per width is enough here.
        let sizes = sizes().filter(|(w, h, il)| !il || INTERLACED[w / 2 % 3] == *h);
        for (w, h, interlaced) in sizes.chain(large) {
            let rows = if interlaced { h / 2 } else { h };
            let hash = &mut hashes[usize::from(rows % 8 != 0)];
            for noise in if h < 200 { &[0u64, 15, 255][..] } else { &[15] } {
                for source in Source::ALL {
                    let mut planes = source.smooth((w, h), interlaced);
                    for b in planes.iter_mut().flatten() {
                        *b = b.wrapping_add((random.next() & noise) as u8);
                    }
                    let mut enc = codec((w, h), VmxProfile::OmtHq, false);
                    let mut packet = source.encode(&mut enc, &planes, (w, h), w, interlaced);
                    add(hash, &packet);
                    let mut dec = codec((w, h), VmxProfile::Default, false);
                    dec.load_from(&mut packet).expect("load");
                    for layout in Layout::ALL {
                        add(hash, &decode_guarded(&mut dec, layout, (w, h), layout.row(w)));
                    }
                }
            }
        }
        assert_eq!(
            hashes,
            [0x0D78_2598_68F9_CF44, 0x6403_1B84_8E98_34F0],
            "{hashes:#x?}"
        );
    }

    #[test]
    fn probe_reports_a_live_instance() {
        assert_eq!(probe(), "VMX 1080p instance OK ✓");
    }
}

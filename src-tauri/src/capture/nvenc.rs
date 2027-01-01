//! Minimal, zero-dependency dynamic FFI wrapper for `nvEncodeAPI64.dll` (NVENC API 12.1).
//!
//! All struct sizes, field offsets, bitfield masks, and version constants are pinned
//! against official `nv-codec-headers` (`n12.1.14.0`, MSVC x64 layout).

#![cfg(windows)]

use std::ffi::c_void;
use std::sync::OnceLock;
use windows::core::{Interface, PCSTR, PCWSTR};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Multithread, ID3D11Texture2D};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

// ── NVENC 12.1 ABI Constants (MSVC x64 verified) ────────────────────────────
const NVENCAPI_VERSION: u32 = 0x0100_000c; // major=12, minor=1
const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = 0x7102_000c;
const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = 0x7101_000c;
const NV_ENC_PRESET_CONFIG_VER: u32 = 0xf104_000c;
const NV_ENC_CONFIG_VER: u32 = 0xf108_000c;
const NV_ENC_INITIALIZE_PARAMS_VER: u32 = 0xf106_000c;
const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = 0x7101_000c;
const NV_ENC_REGISTER_RESOURCE_VER: u32 = 0x7104_000c;
const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = 0x7104_000c;
const NV_ENC_PIC_PARAMS_VER: u32 = 0xf106_000c;
const NV_ENC_LOCK_BITSTREAM_VER: u32 = 0xf101_000c;

const NV_ENC_SUCCESS: u32 = 0;
const NV_ENC_DEVICE_TYPE_DIRECTX: u32 = 0;
const NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX: u32 = 0;
const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x0000_0001;
const NV_ENC_INPUT_IMAGE: u32 = 0;
const NV_ENC_TUNING_INFO_HIGH_QUALITY: u32 = 1;
const NV_ENC_PARAMS_RC_VBR: u32 = 1;
const NV_ENC_PIC_STRUCT_FRAME: u32 = 1;
const NV_ENC_PIC_TYPE_IDR: u32 = 3;
const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const NV_ENC_CODEC_H264_GUID: Guid = Guid {
    data1: 0x6bc8_2762,
    data2: 0x4e63,
    data3: 0x4ca4,
    data4: [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
};

const NV_ENC_PRESET_P4_GUID: Guid = Guid {
    data1: 0x90a7_b826,
    data2: 0xdf06,
    data3: 0x4862,
    data4: [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
};

const NV_ENC_H264_PROFILE_HIGH_GUID: Guid = Guid {
    data1: 0xe7cb_c309,
    data2: 0x4f7a,
    data3: 0x4b89,
    data4: [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10],
};

/// 8-byte aligned raw buffer for exact-offset C ABI interop with `nvEncodeAPI64.dll`.
#[repr(C, align(8))]
struct NvBuf<const N: usize>([u8; N]);

impl<const N: usize> NvBuf<N> {
    fn zeroed() -> Self {
        Self([0u8; N])
    }

    #[inline]
    fn as_mut_ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr() as *mut c_void
    }

    #[inline]
    fn put_u8(&mut self, off: usize, v: u8) {
        self.0[off] = v;
    }

    #[inline]
    fn put_u32(&mut self, off: usize, v: u32) {
        self.0[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    #[inline]
    fn get_u32(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.0[off..off + 4].try_into().unwrap())
    }

    #[inline]
    fn put_u64(&mut self, off: usize, v: u64) {
        self.0[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    #[inline]
    fn put_ptr(&mut self, off: usize, p: *mut c_void) {
        self.put_u64(off, p as usize as u64);
    }

    #[inline]
    fn get_ptr(&self, off: usize) -> *mut c_void {
        u64::from_le_bytes(self.0[off..off + 8].try_into().unwrap()) as usize as *mut c_void
    }

    #[inline]
    fn put_guid(&mut self, off: usize, g: Guid) {
        self.put_u32(off, g.data1);
        self.0[off + 4..off + 6].copy_from_slice(&g.data2.to_le_bytes());
        self.0[off + 6..off + 8].copy_from_slice(&g.data3.to_le_bytes());
        self.0[off + 8..off + 16].copy_from_slice(&g.data4);
    }
}

type FnGetMaxVersion = unsafe extern "system" fn(*mut u32) -> u32;
type FnCreateInstance = unsafe extern "system" fn(*mut c_void) -> u32;
type FnOpenEncodeSessionEx = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> u32;
type FnGetPresetConfigEx =
    unsafe extern "system" fn(*mut c_void, Guid, Guid, u32, *mut c_void) -> u32;
type FnInitializeEncoder = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
type FnCreateBitstreamBuffer = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
type FnDestroyBitstreamBuffer = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
type FnRegisterResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
type FnUnregisterResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
type FnMapInputResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
type FnUnmapInputResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
type FnEncodePicture = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
type FnLockBitstream = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
type FnUnlockBitstream = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
type FnDestroyEncoder = unsafe extern "system" fn(*mut c_void) -> u32;

struct NvencApi {
    open_session_ex: FnOpenEncodeSessionEx,
    get_preset_config_ex: FnGetPresetConfigEx,
    initialize_encoder: FnInitializeEncoder,
    create_bitstream_buffer: FnCreateBitstreamBuffer,
    destroy_bitstream_buffer: FnDestroyBitstreamBuffer,
    register_resource: FnRegisterResource,
    unregister_resource: FnUnregisterResource,
    map_input_resource: FnMapInputResource,
    unmap_input_resource: FnUnmapInputResource,
    encode_picture: FnEncodePicture,
    lock_bitstream: FnLockBitstream,
    unlock_bitstream: FnUnlockBitstream,
    destroy_encoder: FnDestroyEncoder,
}

// Function pointers from a permanently loaded system DLL are thread-safe to share.
unsafe impl Send for NvencApi {}
unsafe impl Sync for NvencApi {}

static NVENC_API: OnceLock<Result<NvencApi, String>> = OnceLock::new();

fn load_api() -> Result<&'static NvencApi, String> {
    let res = NVENC_API.get_or_init(|| unsafe {
        let dll_name: Vec<u16> = "nvEncodeAPI64.dll\0".encode_utf16().collect();
        let hmod = LoadLibraryW(PCWSTR(dll_name.as_ptr()))
            .map_err(|e| format!("nvEncodeAPI64.dll not available: {e}"))?;

        let get_max_ver_ptr = GetProcAddress(hmod, PCSTR(b"NvEncodeAPIGetMaxSupportedVersion\0".as_ptr()))
            .ok_or_else(|| "Missing NvEncodeAPIGetMaxSupportedVersion".to_string())?;
        let get_max_ver: FnGetMaxVersion = std::mem::transmute(get_max_ver_ptr);
        let mut max_ver = 0u32;
        let rc = get_max_ver(&mut max_ver);
        if rc != NV_ENC_SUCCESS {
            return Err(format!("NvEncodeAPIGetMaxSupportedVersion failed: {rc}"));
        }
        let major = max_ver >> 4;
        let minor = max_ver & 0xF;
        if major < 12 || (major == 12 && minor < 1) {
            return Err(format!(
                "NVENC driver API {major}.{minor} is older than required 12.1"
            ));
        }

        let create_inst_ptr = GetProcAddress(hmod, PCSTR(b"NvEncodeAPICreateInstance\0".as_ptr()))
            .ok_or_else(|| "Missing NvEncodeAPICreateInstance".to_string())?;
        let create_inst: FnCreateInstance = std::mem::transmute(create_inst_ptr);

        let mut fns = NvBuf::<2552>::zeroed();
        fns.put_u32(0, NV_ENCODE_API_FUNCTION_LIST_VER);
        let rc = create_inst(fns.as_mut_ptr());
        if rc != NV_ENC_SUCCESS {
            return Err(format!("NvEncodeAPICreateInstance failed: {rc}"));
        }

        let read_fn = |off: usize, name: &str| -> Result<*mut c_void, String> {
            let p = fns.get_ptr(off);
            if p.is_null() {
                Err(format!("NVENC function pointer {name} is null"))
            } else {
                Ok(p)
            }
        };

        Ok(NvencApi {
            open_session_ex: std::mem::transmute(read_fn(240, "nvEncOpenEncodeSessionEx")?),
            get_preset_config_ex: std::mem::transmute(read_fn(320, "nvEncGetEncodePresetConfigEx")?),
            initialize_encoder: std::mem::transmute(read_fn(96, "nvEncInitializeEncoder")?),
            create_bitstream_buffer: std::mem::transmute(read_fn(120, "nvEncCreateBitstreamBuffer")?),
            destroy_bitstream_buffer: std::mem::transmute(read_fn(128, "nvEncDestroyBitstreamBuffer")?),
            register_resource: std::mem::transmute(read_fn(248, "nvEncRegisterResource")?),
            unregister_resource: std::mem::transmute(read_fn(256, "nvEncUnregisterResource")?),
            map_input_resource: std::mem::transmute(read_fn(208, "nvEncMapInputResource")?),
            unmap_input_resource: std::mem::transmute(read_fn(216, "nvEncUnmapInputResource")?),
            encode_picture: std::mem::transmute(read_fn(136, "nvEncEncodePicture")?),
            lock_bitstream: std::mem::transmute(read_fn(144, "nvEncLockBitstream")?),
            unlock_bitstream: std::mem::transmute(read_fn(152, "nvEncUnlockBitstream")?),
            destroy_encoder: std::mem::transmute(read_fn(224, "nvEncDestroyEncoder")?),
        })
    });
    res.as_ref().map_err(|e| e.clone())
}

/// Returns `true` if `nvEncodeAPI64.dll` (API >= 12.1) is installed and loads cleanly.
pub fn is_available() -> bool {
    load_api().is_ok()
}

pub struct EncodedFrame {
    pub bytes: Vec<u8>,
    pub is_idr: bool,
}

/// Constant-quality target plus the bitrate it may not exceed.
#[derive(Debug, Clone, Copy)]
pub struct EncodeQuality {
    pub cq: u8,
    pub max_kbps: u32,
}

/// Zero-copy D3D11 -> NVENC H.264 hardware encoding session.
pub struct NvencSession {
    api: &'static NvencApi,
    encoder: *mut c_void,
    bitstream_buf: *mut c_void,
    registered_res: *mut c_void,
    width: u32,
    height: u32,
    fps: u32,
    // Keep D3D11 device & texture alive for the lifetime of the NVENC session.
    _device: ID3D11Device,
    _texture: ID3D11Texture2D,
}

impl NvencSession {
    /// Opens a zero-copy D3D11 NVENC H.264 session bound to `nv12_texture` (must be `DXGI_FORMAT_NV12`).
    pub fn new(
        device: &ID3D11Device,
        nv12_texture: &ID3D11Texture2D,
        width: u32,
        height: u32,
        fps: u32,
        quality: EncodeQuality,
        gop_frames: u32,
    ) -> Result<Self, String> {
        let api = load_api()?;

        // Critical: NVENC accesses the D3D11 device from internal driver threads.
        unsafe {
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        // 1. Open encode session on the D3D11 device
        let mut open_params = NvBuf::<1552>::zeroed();
        open_params.put_u32(0, NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER);
        open_params.put_u32(4, NV_ENC_DEVICE_TYPE_DIRECTX);
        open_params.put_ptr(8, device.as_raw());
        open_params.put_u32(24, NVENCAPI_VERSION);

        let mut encoder: *mut c_void = std::ptr::null_mut();
        let rc = unsafe { (api.open_session_ex)(open_params.as_mut_ptr(), &mut encoder) };
        if rc != NV_ENC_SUCCESS || encoder.is_null() {
            if !encoder.is_null() {
                let _ = unsafe { (api.destroy_encoder)(encoder) };
            }
            return Err(format!("nvEncOpenEncodeSessionEx failed: status={rc}"));
        }

        // Guard helper so any early error cleanly destroys the encoder
        let mut session = Self {
            api,
            encoder,
            bitstream_buf: std::ptr::null_mut(),
            registered_res: std::ptr::null_mut(),
            width,
            height,
            fps: fps.max(15),
            _device: device.clone(),
            _texture: nv12_texture.clone(),
        };

        // 2. Query P4 High-Quality preset config
        let mut preset_cfg = NvBuf::<5128>::zeroed();
        preset_cfg.put_u32(0, NV_ENC_PRESET_CONFIG_VER);
        preset_cfg.put_u32(8, NV_ENC_CONFIG_VER); // presetCfg.version
        let rc = unsafe {
            (api.get_preset_config_ex)(
                encoder,
                NV_ENC_CODEC_H264_GUID,
                NV_ENC_PRESET_P4_GUID,
                NV_ENC_TUNING_INFO_HIGH_QUALITY,
                preset_cfg.as_mut_ptr(),
            )
        };
        if rc != NV_ENC_SUCCESS {
            return Err(format!("nvEncGetEncodePresetConfigEx failed: status={rc}"));
        }

        // Copy presetCfg (3584 bytes starting at offset 8 of NV_ENC_PRESET_CONFIG)
        let mut enc_cfg = NvBuf::<3584>::zeroed();
        enc_cfg.0.copy_from_slice(&preset_cfg.0[8..8 + 3584]);
        enc_cfg.put_u32(0, NV_ENC_CONFIG_VER);
        enc_cfg.put_guid(4, NV_ENC_H264_PROFILE_HIGH_GUID);
        enc_cfg.put_u32(20, gop_frames.max(1)); // gopLength
        enc_cfg.put_u32(24, 1); // frameIntervalP = 1 (no B-frames -> zero reorder latency)

        // Rate control (rcParams at offset 40)
        const RC_OFF: usize = 40;
        let max_bps = quality.max_kbps.max(1_000).saturating_mul(1_000);
        enc_cfg.put_u32(RC_OFF + 4, NV_ENC_PARAMS_RC_VBR);
        enc_cfg.put_u32(RC_OFF + 20, 0); // averageBitRate = 0 (CQ-driven VBR)
        enc_cfg.put_u32(RC_OFF + 24, max_bps); // maxBitRate
        enc_cfg.put_u32(RC_OFF + 28, max_bps.saturating_mul(2)); // vbvBufferSize
        enc_cfg.put_u32(RC_OFF + 32, max_bps); // vbvInitialDelay
        // Bitfield word at rcParams + 36: enableAQ (0x8) ON, enableLookahead (0x20) OFF
        let mut rc_bits = enc_cfg.get_u32(RC_OFF + 36);
        rc_bits |= 0x0000_0008; // enableAQ = 1
        rc_bits &= !0x0000_0020; // enableLookahead = 0
        enc_cfg.put_u32(RC_OFF + 36, rc_bits);
        enc_cfg.put_u8(RC_OFF + 88, quality.cq); // targetQuality
        enc_cfg.put_u8(RC_OFF + 89, 0); // targetQualityLSB = 0

        // H.264 codec config (encodeCodecConfig at offset 168)
        const H264_OFF: usize = 168;
        let mut h264_bits = enc_cfg.get_u32(H264_OFF);
        h264_bits |= 0x0000_1000; // repeatSPSPPS = 1
        enc_cfg.put_u32(H264_OFF, h264_bits);
        enc_cfg.put_u32(H264_OFF + 8, gop_frames.max(1)); // idrPeriod

        // BT.709 Studio/TV-range VUI parameters (h264VUIParameters at H264_OFF + 72)
        const VUI_OFF: usize = H264_OFF + 72;
        enc_cfg.put_u32(VUI_OFF + 8, 1); // videoSignalTypePresentFlag = 1
        enc_cfg.put_u32(VUI_OFF + 12, 5); // videoFormat = unspecified (5)
        enc_cfg.put_u32(VUI_OFF + 16, 0); // videoFullRangeFlag = 0 (TV/limited range)
        enc_cfg.put_u32(VUI_OFF + 20, 1); // colourDescriptionPresentFlag = 1
        enc_cfg.put_u32(VUI_OFF + 24, 1); // colourPrimaries = BT.709 (1)
        enc_cfg.put_u32(VUI_OFF + 28, 1); // transferCharacteristics = BT.709 (1)
        enc_cfg.put_u32(VUI_OFF + 32, 1); // colourMatrix = BT.709 (1)

        // 3. Initialize encoder
        let mut init = NvBuf::<1808>::zeroed();
        init.put_u32(0, NV_ENC_INITIALIZE_PARAMS_VER);
        init.put_guid(4, NV_ENC_CODEC_H264_GUID);
        init.put_guid(20, NV_ENC_PRESET_P4_GUID);
        init.put_u32(36, width); // encodeWidth
        init.put_u32(40, height); // encodeHeight
        init.put_u32(44, width); // darWidth
        init.put_u32(48, height); // darHeight
        init.put_u32(52, session.fps); // frameRateNum
        init.put_u32(56, 1); // frameRateDen
        init.put_u32(60, 0); // enableEncodeAsync = 0 (sync mode)
        init.put_u32(64, 1); // enablePTD = 1 (encoder manages picture types)
        init.put_ptr(88, enc_cfg.as_mut_ptr()); // encodeConfig
        init.put_u32(96, width); // maxEncodeWidth
        init.put_u32(100, height); // maxEncodeHeight
        init.put_u32(136, NV_ENC_TUNING_INFO_HIGH_QUALITY);

        let rc = unsafe { (api.initialize_encoder)(encoder, init.as_mut_ptr()) };
        if rc != NV_ENC_SUCCESS {
            return Err(format!("nvEncInitializeEncoder failed: status={rc}"));
        }

        // 4. Create bitstream output buffer
        let mut bs = NvBuf::<776>::zeroed();
        bs.put_u32(0, NV_ENC_CREATE_BITSTREAM_BUFFER_VER);
        let rc = unsafe { (api.create_bitstream_buffer)(encoder, bs.as_mut_ptr()) };
        if rc != NV_ENC_SUCCESS {
            return Err(format!("nvEncCreateBitstreamBuffer failed: status={rc}"));
        }
        session.bitstream_buf = bs.get_ptr(16);

        // 5. Register the D3D11 NV12 texture zero-copy
        let mut reg = NvBuf::<1536>::zeroed();
        reg.put_u32(0, NV_ENC_REGISTER_RESOURCE_VER);
        reg.put_u32(4, NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX);
        reg.put_u32(8, width);
        reg.put_u32(12, height);
        reg.put_u32(16, 0); // pitch (ignored for D3D11 textures)
        reg.put_u32(20, 0); // subResourceIndex
        reg.put_ptr(24, nv12_texture.as_raw());
        reg.put_u32(40, NV_ENC_BUFFER_FORMAT_NV12);
        reg.put_u32(44, NV_ENC_INPUT_IMAGE);

        let rc = unsafe { (api.register_resource)(encoder, reg.as_mut_ptr()) };
        if rc != NV_ENC_SUCCESS {
            return Err(format!("nvEncRegisterResource failed: status={rc}"));
        }
        session.registered_res = reg.get_ptr(32);

        Ok(session)
    }

    /// Encodes the currently rendered contents of the registered D3D11 NV12 texture
    /// directly in VRAM and returns the compressed H.264 Annex-B bitstream.
    pub fn encode_frame(
        &mut self,
        force_idr: bool,
        frame_idx: u32,
        timestamp_us: u64,
    ) -> Result<EncodedFrame, String> {
        let mut map = NvBuf::<1544>::zeroed();
        map.put_u32(0, NV_ENC_MAP_INPUT_RESOURCE_VER);
        map.put_ptr(16, self.registered_res);
        let rc = unsafe { (self.api.map_input_resource)(self.encoder, map.as_mut_ptr()) };
        if rc != NV_ENC_SUCCESS {
            return Err(format!("nvEncMapInputResource failed: status={rc}"));
        }
        let mapped_res = map.get_ptr(24);
        let mapped_fmt = map.get_u32(32);

        let encode_res = (|| -> Result<EncodedFrame, String> {
            let mut pic = NvBuf::<3360>::zeroed();
            pic.put_u32(0, NV_ENC_PIC_PARAMS_VER);
            pic.put_u32(4, self.width);
            pic.put_u32(8, self.height);
            pic.put_u32(12, 0); // inputPitch
            let flags = if force_idr {
                NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
            } else {
                0
            };
            pic.put_u32(16, flags);
            pic.put_u32(20, frame_idx);
            pic.put_u64(24, timestamp_us);
            pic.put_u64(32, 1_000_000 / (self.fps as u64));
            pic.put_ptr(40, mapped_res);
            pic.put_ptr(48, self.bitstream_buf);
            pic.put_u32(64, mapped_fmt);
            pic.put_u32(68, NV_ENC_PIC_STRUCT_FRAME);

            let rc = unsafe { (self.api.encode_picture)(self.encoder, pic.as_mut_ptr()) };
            if rc != NV_ENC_SUCCESS {
                return Err(format!("nvEncEncodePicture failed: status={rc}"));
            }

            let mut lock = NvBuf::<1552>::zeroed();
            lock.put_u32(0, NV_ENC_LOCK_BITSTREAM_VER);
            lock.put_ptr(8, self.bitstream_buf);
            let rc = unsafe { (self.api.lock_bitstream)(self.encoder, lock.as_mut_ptr()) };
            if rc != NV_ENC_SUCCESS {
                return Err(format!("nvEncLockBitstream failed: status={rc}"));
            }

            let size = lock.get_u32(36) as usize;
            let ptr = lock.get_ptr(56) as *const u8;
            let pic_type = lock.get_u32(64);
            let bytes = if size > 0 && !ptr.is_null() {
                unsafe { std::slice::from_raw_parts(ptr, size).to_vec() }
            } else {
                Vec::new()
            };

            let _ = unsafe { (self.api.unlock_bitstream)(self.encoder, self.bitstream_buf) };

            Ok(EncodedFrame {
                bytes,
                is_idr: force_idr || pic_type == NV_ENC_PIC_TYPE_IDR,
            })
        })();

        // Always unmap input resource so D3D11 can safely render the next frame into the texture
        let _ = unsafe { (self.api.unmap_input_resource)(self.encoder, mapped_res) };
        encode_res
    }
}

impl Drop for NvencSession {
    fn drop(&mut self) {
        unsafe {
            if !self.registered_res.is_null() {
                let _ = (self.api.unregister_resource)(self.encoder, self.registered_res);
                self.registered_res = std::ptr::null_mut();
            }
            if !self.bitstream_buf.is_null() {
                let _ = (self.api.destroy_bitstream_buffer)(self.encoder, self.bitstream_buf);
                self.bitstream_buf = std::ptr::null_mut();
            }
            if !self.encoder.is_null() {
                let _ = (self.api.destroy_encoder)(self.encoder);
                self.encoder = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

    fn create_test_d3d11_nv12(width: u32, height: u32) -> (ID3D11Device, ID3D11Texture2D) {
        unsafe {
            let mut device = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .expect("D3D11CreateDevice failed");
            let device = device.unwrap();

            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .expect("CreateTexture2D NV12 failed");
            (device, tex.unwrap())
        }
    }

    fn extract_nal_types(annex_b: &[u8]) -> Vec<u8> {
        let mut types = Vec::new();
        let mut i = 0;
        while i + 4 < annex_b.len() {
            if annex_b[i] == 0 && annex_b[i + 1] == 0 {
                if annex_b[i + 2] == 1 {
                    types.push(annex_b[i + 3] & 0x1F);
                    i += 3;
                    continue;
                } else if annex_b[i + 2] == 0 && annex_b[i + 3] == 1 {
                    types.push(annex_b[i + 4] & 0x1F);
                    i += 4;
                    continue;
                }
            }
            i += 1;
        }
        types
    }

    #[test]
    fn test_nvenc_d3d11_session_encodes_solid_frame() {
        assert!(is_available(), "Expected nvEncodeAPI64.dll on NVIDIA GPU");
        let (device, tex) = create_test_d3d11_nv12(1920, 1080);
        let mut sess = NvencSession::new(&device, &tex, 1920, 1080, 60, EncodeQuality { cq: 24, max_kbps: 10_000 }, 30)
            .expect("NvencSession::new failed");

        let f0 = sess.encode_frame(true, 0, 0).expect("IDR frame encode failed");
        assert!(f0.is_idr);
        assert!(!f0.bytes.is_empty());
        let nals = extract_nal_types(&f0.bytes);
        assert!(nals.contains(&7), "Missing SPS NAL in IDR frame: {nals:?}");
        assert!(nals.contains(&8), "Missing PPS NAL in IDR frame: {nals:?}");
        assert!(nals.contains(&5), "Missing IDR slice NAL in IDR frame: {nals:?}");

        for idx in 1..5u32 {
            let f = sess
                .encode_frame(false, idx, (idx as u64) * 16_667)
                .expect("P-frame encode failed");
            assert!(!f.bytes.is_empty());
        }
    }

    #[test]
    fn test_nvenc_keeps_up_with_120_fps() {
        let (device, tex) = create_test_d3d11_nv12(2560, 1440);
        let quality = EncodeQuality { cq: 17, max_kbps: 90_000 };
        let mut sess = NvencSession::new(&device, &tex, 2560, 1440, 120, quality, 60)
            .expect("1440p120 session failed");
        sess.encode_frame(true, 0, 0).expect("IDR frame encode failed");
        let started = std::time::Instant::now();
        for idx in 1..=120u32 {
            sess.encode_frame(idx % 60 == 0, idx, (idx as u64) * 8_333)
                .expect("frame encode failed");
        }
        let elapsed = started.elapsed();
        eprintln!("120 frames at 1440p took {elapsed:?}");
        assert!(elapsed.as_secs_f64() < 1.0, "too slow for 120 fps: {elapsed:?}");
    }

    #[test]
    fn test_nvenc_recreates_after_reset() {
        for _ in 0..2 {
            let (device, tex) = create_test_d3d11_nv12(1280, 720);
            let mut sess = NvencSession::new(&device, &tex, 1280, 720, 60, EncodeQuality { cq: 24, max_kbps: 8_000 }, 30)
                .expect("NvencSession::new failed");
            let f0 = sess.encode_frame(true, 0, 0).expect("IDR encode failed");
            assert!(f0.is_idr && !f0.bytes.is_empty());
            drop(sess);
        }
    }
}

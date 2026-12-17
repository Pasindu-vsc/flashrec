//! Zero-copy-to-CPU video path:
//!
//!   DXGI Desktop Duplication  ->  GPU copy  ->  D3D11 video processor (BGRA -> NV12)
//!                                                   ->  hardware encoder (Media Foundation)
//!
//! Every frame stays in VRAM from capture to encode.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use windows::core::{IInspectable, Interface};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HANDLE, HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
use windows::Win32::Media::MediaFoundation::IMFSample;
use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow};

use crate::encoder::{sample_from_texture, Encoder};
use crate::shot::ShotTarget;
use crate::util::{qpc_now, qpc_to_hns, scaled_size, stamped_path, Clock, Res, HNS_PER_SEC};

/// NV12 textures in flight between us and the encoder.
const RING: usize = 32;
/// Stop feeding the encoder when this many frames are already inside it.
const MAX_IN_FLIGHT: u32 = (RING as u32) - 6;

#[derive(Default)]
pub struct Stats {
    /// Frames written to the encoder.
    pub encoded: AtomicU64,
    /// Game frames the capture API merged because we were too slow to pick them up.
    pub missed_by_capture: AtomicU64,
    /// Frames discarded because the encoder was saturated.
    pub dropped_encoder: AtomicU64,
    /// CFR ticks that had to be skipped because the whole pipeline stalled.
    pub skipped_ticks: AtomicU64,
    /// Set by the UI / hotkey; the capture thread saves a PNG of its latest frame.
    pub shot_req: AtomicBool,
}

struct Slot {
    view: ID3D11VideoProcessorOutputView,
    sample: IMFSample,
    _tex: ID3D11Texture2D,
}

/// What to record.
#[derive(Clone, Copy, Debug)]
pub enum Target {
    /// Whole monitor via DXGI Desktop Duplication (lowest overhead).
    Monitor(usize),
    /// One window (raw HWND) via Windows Graphics Capture; works even when it is covered.
    Window(isize),
}

enum Source {
    Dup {
        dup: IDXGIOutputDuplication,
        output: IDXGIOutput1,
    },
    Wgc(Wgc),
}

struct Wgc {
    hwnd: HWND,
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    event: HANDLE,
    last_content: (i32, i32),
    /// Maps WGC's frame clock onto our QPC clock (set on the first frame).
    time_offset: Option<i64>,
}

impl Drop for Wgc {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// Settings for one capture run.
pub struct RunOpts {
    pub clock: Clock,
    pub fps: u32,
    /// Constant frame rate (duplicate/skip to a fixed tick) instead of exact present times.
    pub cfr: bool,
    pub shot: ShotTarget,
}

/// One freshly captured frame (already copied into `latest`).
enum Grab {
    New { abs_hns: i64, missed: u32 },
    Idle,
}

pub struct Capture {
    pub device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    src: Source,
    vctx: ID3D11VideoContext,
    vp: ID3D11VideoProcessor,
    latest: ID3D11Texture2D,
    latest_rtv: Option<ID3D11RenderTargetView>,
    latest_view: ID3D11VideoProcessorInputView,
    ring: Vec<Slot>,
    pub width: u32,
    pub height: u32,
    src_w: u32,
    src_h: u32,
}

unsafe impl Send for Capture {}

fn pick_output(monitor: usize) -> Res<(IDXGIAdapter1, IDXGIOutput1)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut n = 0usize;
        let mut a = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut o = 0u32;
            while let Ok(out) = adapter.EnumOutputs(o) {
                if n == monitor {
                    return Ok((adapter, out.cast::<IDXGIOutput1>()?));
                }
                n += 1;
                o += 1;
            }
            a += 1;
        }
    }
    Err(format!("monitor {monitor} not found").into())
}

/// Human-readable monitor list, in the same order `--monitor N` / the GUI uses.
pub fn list_monitors() -> Vec<String> {
    let mut v = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return v;
        };
        let mut a = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut o = 0u32;
            while let Ok(out) = adapter.EnumOutputs(o) {
                if let Ok(d) = out.GetDesc() {
                    let len = d.DeviceName.iter().position(|&c| c == 0).unwrap_or(d.DeviceName.len());
                    let name = String::from_utf16_lossy(&d.DeviceName[..len]);
                    let r = d.DesktopCoordinates;
                    v.push(format!(
                        "{}: {} ({}x{})",
                        v.len(),
                        name,
                        r.right - r.left,
                        r.bottom - r.top
                    ));
                }
                o += 1;
            }
            a += 1;
        }
    }
    v
}

/// Adapter that drives the monitor a window is on (the capture device must live there).
fn adapter_for_window(hwnd: HWND) -> Res<IDXGIAdapter1> {
    unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut a = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut o = 0u32;
            while let Ok(out) = adapter.EnumOutputs(o) {
                if let Ok(d) = out.GetDesc() {
                    if d.Monitor == hmon {
                        return Ok(adapter);
                    }
                }
                o += 1;
            }
            a += 1;
        }
        Ok(factory.EnumAdapters1(0)?)
    }
}

pub(crate) fn adapter_name(a: &IDXGIAdapter1) -> String {
    unsafe {
        match a.GetDesc1() {
            Ok(d) => {
                let len = d
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(d.Description.len());
                String::from_utf16_lossy(&d.Description[..len])
            }
            Err(_) => "unknown adapter".into(),
        }
    }
}

pub(crate) fn fl_name(l: D3D_FEATURE_LEVEL) -> &'static str {
    match l {
        D3D_FEATURE_LEVEL_11_1 => "11_1",
        D3D_FEATURE_LEVEL_11_0 => "11_0",
        D3D_FEATURE_LEVEL_10_1 => "10_1",
        D3D_FEATURE_LEVEL_10_0 => "10_0",
        _ => "other",
    }
}

/// Create the D3D11 device, trying progressively more conservative settings: older runtimes reject the
/// 11_1 level, some drivers reject the VIDEO flag, and old GPUs only offer feature level 10.x.
/// Returns the device, its context, the level obtained and a description of the attempt that worked.
pub(crate) unsafe fn create_device_info(
    adapter: &IDXGIAdapter1,
) -> Res<(ID3D11Device, ID3D11DeviceContext, D3D_FEATURE_LEVEL, &'static str)> {
    let all = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let no11_1 = &all[1..];
    let bgra_video = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let attempts: [(D3D11_CREATE_DEVICE_FLAG, &[D3D_FEATURE_LEVEL], &'static str); 4] = [
        (bgra_video, &all[..], "BGRA+VIDEO, levels 11_1..10_0"),
        (bgra_video, no11_1, "BGRA+VIDEO, levels 11_0..10_0"),
        (
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            no11_1,
            "BGRA only (driver rejected the VIDEO flag)",
        ),
        (D3D11_CREATE_DEVICE_FLAG(0), no11_1, "no flags"),
    ];
    let mut errors: Vec<String> = Vec::new();
    for (flags, levels, what) in attempts {
        let mut device: Option<ID3D11Device> = None;
        let mut ctx: Option<ID3D11DeviceContext> = None;
        let mut got = D3D_FEATURE_LEVEL::default();
        let r = D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            flags,
            Some(levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut got),
            Some(&mut ctx),
        );
        match (r, device, ctx) {
            (Ok(()), Some(device), Some(ctx)) => {
                // Media Foundation touches this device from its own threads.
                if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                    let _ = mt.SetMultithreadProtected(true);
                }
                return Ok((device, ctx, got, what));
            }
            (Err(e), _, _) => errors.push(format!("{what}: {e}")),
            _ => errors.push(format!("{what}: no device returned")),
        }
    }
    Err(format!(
        "D3D11CreateDevice failed on \"{}\" - {}",
        adapter_name(adapter),
        errors.join("; ")
    )
    .into())
}

unsafe fn create_device(adapter: &IDXGIAdapter1) -> Res<(ID3D11Device, ID3D11DeviceContext)> {
    let (device, ctx, level, what) = create_device_info(adapter)?;
    crate::log::log(&format!(
        "D3D11 device on \"{}\": feature level {} ({what})",
        adapter_name(adapter),
        fl_name(level)
    ));
    Ok((device, ctx))
}

unsafe fn wgc_init(device: &ID3D11Device, hwnd: HWND) -> Res<(Wgc, u32, u32)> {
    if !IsWindow(Some(hwnd)).as_bool() {
        return Err("the selected window no longer exists".into());
    }
    if IsIconic(hwnd).as_bool() {
        return Err("the selected window is minimized - restore it first".into());
    }
    if !GraphicsCaptureSession::IsSupported()? {
        return Err("window capture needs Windows 10 version 1903 or newer".into());
    }
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = interop.CreateForWindow(hwnd)?;
    let size = item.Size()?;
    if size.Width < 16 || size.Height < 16 {
        return Err("the selected window has no visible area".into());
    }
    let dxgi: IDXGIDevice = device.cast()?;
    let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?;
    let d3d: IDirect3DDevice = inspectable.cast()?;
    // Free-threaded pool: we poll it from our own capture thread (no dispatcher needed).
    let pool =
        Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d, DirectXPixelFormat::B8G8R8A8UIntNormalized, 4, size)?;
    let event = CreateEventW(None, false, false, None)?;
    let ev_raw = event.0 as isize;
    pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
        move |_, _| {
            let _ = SetEvent(HANDLE(ev_raw as *mut _));
            Ok(())
        },
    ))?;
    let session = pool.CreateCaptureSession(&item)?;
    // Best effort: no cursor, no yellow border, allow > 60 fps (the last two need newer Windows).
    let _ = session.SetIsCursorCaptureEnabled(false);
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 10_000 });
    session.StartCapture()?;
    Ok((
        Wgc {
            hwnd,
            _item: item,
            pool,
            session,
            event,
            last_content: (size.Width, size.Height),
            time_offset: None,
        },
        size.Width as u32,
        size.Height as u32,
    ))
}

impl Capture {
    pub fn new(target: Target, max_height: Option<u32>) -> Res<Self> {
        unsafe {
            // The device MUST live on the adapter that drives the monitor / window.
            let (adapter, mon_output) = match target {
                Target::Monitor(i) => {
                    let (a, o) = pick_output(i)?;
                    (a, Some(o))
                }
                Target::Window(h) => (adapter_for_window(HWND(h as *mut _))?, None),
            };
            let (device, ctx) = create_device(&adapter)?;

            let (src, src_w, src_h) = match (target, mon_output) {
                (Target::Monitor(_), Some(output)) => {
                    let dup = output.DuplicateOutput(&device).map_err(|e| {
                        format!(
                            "DuplicateOutput failed ({e}). Exclusive-fullscreen apps, another \
                             duplicating tool, or a remote session can cause this. \
                             Use borderless / windowed-fullscreen mode, or capture the window instead."
                        )
                    })?;
                    let d = dup.GetDesc();
                    (Source::Dup { dup, output }, d.ModeDesc.Width, d.ModeDesc.Height)
                }
                (Target::Window(h), _) => {
                    let (w, sw, sh) = wgc_init(&device, HWND(h as *mut _))?;
                    (Source::Wgc(w), sw, sh)
                }
                _ => return Err("invalid capture target".into()),
            };
            // Output size (even numbers for NV12); optionally downscaled on the GPU.
            let (width, height) = scaled_size(src_w, src_h, max_height);
            let scaled = (width, height) != (src_w & !1, src_h & !1);

            // Latest captured frame (BGRA) - lives in VRAM, used for VFR and CFR alike.
            let latest = make_tex(
                &device,
                src_w,
                src_h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            )?;
            let mut latest_rtv: Option<ID3D11RenderTargetView> = None;
            device.CreateRenderTargetView(&latest, None, Some(&mut latest_rtv))?;
            if let Some(rtv) = latest_rtv.as_ref() {
                ctx.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }

            // GPU colour-space converter / scaler.
            let vdev: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| format!("ID3D11VideoDevice unsupported: {e}"))?;
            let vctx: ID3D11VideoContext = ctx.cast().map_err(|e| format!("ID3D11VideoContext unsupported: {e}"))?;
            let cd = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputWidth: src_w,
                InputHeight: src_h,
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                ..Default::default()
            };
            let venum = vdev
                .CreateVideoProcessorEnumerator(&cd)
                .map_err(|e| format!("CreateVideoProcessorEnumerator failed: {e}"))?;
            let vp = vdev
                .CreateVideoProcessor(&venum, 0)
                .map_err(|e| format!("CreateVideoProcessor failed: {e}"))?;

            // Not scaling: crop the odd pixel row/column. Scaling: use the whole source.
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            };
            let src_rect = if scaled {
                RECT {
                    left: 0,
                    top: 0,
                    right: src_w as i32,
                    bottom: src_h as i32,
                }
            } else {
                dst_rect
            };
            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src_rect));
            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst_rect));
            vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&dst_rect));
            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            // Input: full-range RGB. Output: BT.709, limited (16-235) range.
            let cs_in = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            let cs_out = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: (1 << 2) | (1 << 4),
            };
            vctx.VideoProcessorSetStreamColorSpace(&vp, 0, &cs_in);
            vctx.VideoProcessorSetOutputColorSpace(&vp, &cs_out);

            let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut latest_view: Option<ID3D11VideoProcessorInputView> = None;
            vdev.CreateVideoProcessorInputView(&latest, &venum, &iv_desc, Some(&mut latest_view))
                .map_err(|e| format!("CreateVideoProcessorInputView failed: {e}"))?;
            let latest_view = latest_view.ok_or("no input view")?;

            // Pre-allocate every NV12 texture + sample once. No allocation while recording.
            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut ring = Vec::with_capacity(RING);
            for _ in 0..RING {
                let tex = make_tex(
                    &device,
                    width,
                    height,
                    DXGI_FORMAT_NV12,
                    D3D11_BIND_RENDER_TARGET.0 as u32,
                )
                .or_else(|_| make_tex(&device, width, height, DXGI_FORMAT_NV12, 0))
                .map_err(|e| format!("NV12 texture failed: {e}"))?;
                let mut view: Option<ID3D11VideoProcessorOutputView> = None;
                vdev.CreateVideoProcessorOutputView(&tex, &venum, &ov_desc, Some(&mut view))
                    .map_err(|e| format!("CreateVideoProcessorOutputView failed: {e}"))?;
                let sample = sample_from_texture(&tex)?;
                ring.push(Slot {
                    view: view.ok_or("no output view")?,
                    sample,
                    _tex: tex,
                });
            }

            Ok(Self {
                device,
                ctx,
                src,
                vctx,
                vp,
                latest,
                latest_rtv,
                latest_view,
                ring,
                width,
                height,
                src_w,
                src_h,
            })
        }
    }

    /// BGRA `latest` -> NV12 ring slot `idx` (entirely on the GPU).
    unsafe fn convert(&self, idx: usize) -> Res<()> {
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: ManuallyDrop::new(Some(self.latest_view.clone())),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };
        let mut streams = [stream];
        let r = self.vctx.VideoProcessorBlt(&self.vp, &self.ring[idx].view, 0, &streams);
        // pInputSurface is ManuallyDrop: release our clone of the view explicitly.
        ManuallyDrop::drop(&mut streams[0].pInputSurface);
        r?;
        Ok(())
    }

    /// Wait up to `timeout_ms` for a new frame and copy it into `latest`.
    unsafe fn grab(&mut self, timeout_ms: u32, stop: &AtomicBool, accept_any: bool) -> Res<Grab> {
        // Split the borrow: the source is mutated, the GPU objects are only read.
        let (ctx, latest, latest_rtv, src_w, src_h) =
            (&self.ctx, &self.latest, &self.latest_rtv, self.src_w, self.src_h);
        match &mut self.src {
            Source::Dup { dup, output } => {
                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut res: Option<IDXGIResource> = None;
                match dup.AcquireNextFrame(timeout_ms, &mut info, &mut res) {
                    Ok(()) => {
                        let missed = info.AccumulatedFrames.saturating_sub(1);
                        // LastPresentTime == 0 means "only the mouse moved" (but accept the very
                        // first frame anyway so a static screen still produces a picture).
                        let is_new = info.LastPresentTime != 0 || accept_any;
                        if is_new {
                            if let Some(r) = res.as_ref() {
                                let tex: ID3D11Texture2D = r.cast()?;
                                ctx.CopyResource(latest, &tex);
                            }
                        }
                        drop(res);
                        // Give the frame back immediately so DWM / the game never wait on us.
                        dup.ReleaseFrame()?;
                        if is_new {
                            let freq = crate::util::qpc_freq();
                            let q = if info.LastPresentTime != 0 {
                                info.LastPresentTime
                            } else {
                                qpc_now()
                            };
                            Ok(Grab::New {
                                abs_hns: qpc_to_hns(q, freq),
                                missed,
                            })
                        } else {
                            Ok(Grab::Idle)
                        }
                    }
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(Grab::Idle),
                    Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                        // Mode change / fullscreen switch / UAC: re-open the duplication.
                        reopen_dup(dup, output, &self.device, src_w, src_h, stop)?;
                        Ok(Grab::Idle)
                    }
                    Err(e) => Err(e.into()),
                }
            }
            Source::Wgc(w) => {
                if !IsWindow(Some(w.hwnd)).as_bool() {
                    return Err("the captured window was closed".into());
                }
                let mut newest = None;
                let mut missed = 0u32;
                for attempt in 0..2 {
                    while let Ok(f) = w.pool.TryGetNextFrame() {
                        if let Some(prev) = newest.replace(f) {
                            missed += 1;
                            let _ = prev.Close();
                        }
                    }
                    if newest.is_some() || attempt == 1 {
                        break;
                    }
                    WaitForSingleObject(w.event, timeout_ms);
                }
                let Some(frame) = newest else { return Ok(Grab::Idle) };

                let cs = frame.ContentSize()?;
                let tex: ID3D11Texture2D = frame
                    .Surface()?
                    .cast::<IDirect3DDxgiInterfaceAccess>()?
                    .GetInterface::<ID3D11Texture2D>()?;
                let (cw, ch) = (
                    (cs.Width.max(0) as u32).min(src_w),
                    (cs.Height.max(0) as u32).min(src_h),
                );
                // The window was resized: clear leftovers so stale pixels do not show.
                if (cs.Width, cs.Height) != w.last_content {
                    w.last_content = (cs.Width, cs.Height);
                    if let Some(rtv) = latest_rtv.as_ref() {
                        ctx.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
                    }
                }
                let b = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: cw,
                    bottom: ch,
                    back: 1,
                };
                ctx.CopySubresourceRegion(latest, 0, 0, 0, 0, &tex, 0, Some(&b));
                let abs = frame.SystemRelativeTime()?.Duration;
                let _ = frame.Close();
                // Anchor WGC's clock to ours on the first frame so a different epoch can never
                // collapse every timestamp to zero.
                let off = *w
                    .time_offset
                    .get_or_insert_with(|| qpc_to_hns(qpc_now(), crate::util::qpc_freq()) - abs);
                Ok(Grab::New {
                    abs_hns: abs + off,
                    missed,
                })
            }
        }
    }

    /// Copy the latest frame to CPU memory: (width, height, tightly packed BGRA rows).
    unsafe fn read_latest(&self) -> Res<(u32, u32, Vec<u8>)> {
        let (w, h) = (self.src_w, self.src_h);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        self.device.CreateTexture2D(&desc, None, Some(&mut staging))?;
        let staging = staging.ok_or("staging texture failed")?;
        self.ctx.CopyResource(&staging, &self.latest);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        self.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
        let row = (w * 4) as usize;
        let mut out = vec![0u8; row * h as usize];
        for y in 0..h as usize {
            let src = (m.pData as *const u8).add(y * m.RowPitch as usize);
            std::ptr::copy_nonoverlapping(src, out.as_mut_ptr().add(y * row), row);
        }
        self.ctx.Unmap(&staging, 0);
        Ok((w, h, out))
    }

    /// One-shot capture of a single frame (used for screenshots while not recording).
    pub fn snapshot(mut self) -> Res<(u32, u32, Vec<u8>)> {
        unsafe {
            let never = AtomicBool::new(false);
            let t0 = std::time::Instant::now();
            while t0.elapsed() < std::time::Duration::from_millis(2000) {
                if let Grab::New { .. } = self.grab(100, &never, true)? {
                    // Give window capture one more beat so the first frame is real content.
                    return self.read_latest();
                }
            }
        }
        Err("no frame arrived (is the window minimized or protected?)".into())
    }

    /// Main capture loop. Runs on its own thread until `stop` is set.
    pub fn run(mut self, enc: Arc<Encoder>, stop: Arc<AtomicBool>, stats: Arc<Stats>, opts: RunOpts) -> Res<()> {
        let RunOpts { clock, fps, cfr, shot } = opts;
        unsafe {
            // MMCSS: tell Windows this is a latency-critical capture thread.
            let mut task = 0u32;
            let _ = AvSetMmThreadCharacteristicsW(windows::core::w!("Capture"), &mut task);

            let dur_hns = HNS_PER_SEC / fps as i64;
            // Exact tick times: no accumulated rounding error over hours of recording.
            let tick_qpc = |n: i64| clock.t0_qpc + (n as i128 * clock.freq as i128 / fps as i128) as i64;
            let tick_hns = |n: i64| (n as i128 * HNS_PER_SEC as i128 / fps as i128) as i64;
            let t0_hns = clock.t0_hns();

            let mut next_slot = 0usize;
            let mut last_ts = -1i64;
            let mut have_frame = false;
            let mut latest_ts = 0i64;
            let mut tick: i64 = 1; // CFR tick counter (tick 0 == t0)
            let mut backpressure_ok = true;

            // Submit the current `latest` texture with timestamp `ts`.
            let mut submit = |this: &Capture, ts: i64| -> Res<()> {
                let ts = if ts <= last_ts { last_ts + 1 } else { ts };
                if backpressure_ok {
                    match enc.video_in_flight() {
                        Some(n) if n >= MAX_IN_FLIGHT => {
                            stats.dropped_encoder.fetch_add(1, Ordering::Relaxed);
                            return Ok(());
                        }
                        Some(_) => {}
                        None => backpressure_ok = false,
                    }
                }
                let idx = next_slot % RING;
                next_slot += 1;
                this.convert(idx)?;
                let s = &this.ring[idx].sample;
                s.SetSampleTime(ts)?;
                s.SetSampleDuration(dur_hns)?;
                enc.write_video(s)?;
                last_ts = ts;
                stats.encoded.fetch_add(1, Ordering::Relaxed);
                Ok(())
            };

            while !stop.load(Ordering::Relaxed) {
                // In CFR mode wake up for the next tick; in VFR mode just wait for frames.
                let timeout_ms = if cfr {
                    let due = tick_qpc(tick);
                    let ms = ((due - qpc_now()).max(0) * 1000 / clock.freq) as u32;
                    ms.min(1000 / fps.max(1) + 1)
                } else {
                    100
                };

                match self.grab(timeout_ms, &stop, !have_frame)? {
                    Grab::New { abs_hns, missed } => {
                        stats.missed_by_capture.fetch_add(missed as u64, Ordering::Relaxed);
                        latest_ts = (abs_hns - t0_hns).max(0);
                        have_frame = true;
                        if !cfr {
                            submit(&self, latest_ts)?;
                        }
                    }
                    Grab::Idle => {}
                }

                if have_frame && stats.shot_req.swap(false, Ordering::Relaxed) {
                    match self.read_latest() {
                        Ok((w, h, data)) => {
                            crate::shot::save_async(stamped_path(&shot.dir, &shot.prefix, "png"), w, h, data)
                        }
                        Err(e) => crate::session::note(format!("Screenshot failed: {e}")),
                    }
                }

                if cfr {
                    let now = qpc_now();
                    if now >= tick_qpc(tick) {
                        if have_frame {
                            submit(&self, tick_hns(tick))?;
                        }
                        // If we fell more than a tick behind, jump ahead instead of bursting.
                        let target = ((now - clock.t0_qpc) as i128 * fps as i128 / clock.freq as i128) as i64 + 1;
                        if target > tick + 1 {
                            stats
                                .skipped_ticks
                                .fetch_add((target - tick - 1) as u64, Ordering::Relaxed);
                        }
                        tick = target.max(tick + 1);
                    }
                }
            }
            let _ = latest_ts;
            Ok(())
        }
    }
}

unsafe fn reopen_dup(
    dup: &mut IDXGIOutputDuplication,
    output: &IDXGIOutput1,
    device: &ID3D11Device,
    src_w: u32,
    src_h: u32,
    stop: &AtomicBool,
) -> Res<()> {
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if let Ok(d) = output.DuplicateOutput(device) {
            let desc = d.GetDesc();
            if desc.ModeDesc.Width != src_w || desc.ModeDesc.Height != src_h {
                return Err("display resolution changed while recording; stopping".into());
            }
            *dup = d;
            return Ok(());
        }
    }
    Ok(())
}

pub(crate) unsafe fn make_tex(dev: &ID3D11Device, w: u32, h: u32, fmt: DXGI_FORMAT, bind: u32) -> Res<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: fmt,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    dev.CreateTexture2D(&desc, None, Some(&mut tex))?;
    Ok(tex.ok_or("texture creation failed")?)
}

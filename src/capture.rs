// capture.rs
//! Zero-copy-to-CPU video path:
//!
//!   Windows Graphics Capture (monitor or window) -> GPU copy -> D3D11 video processor (BGRA -> NV12)
//!                                                            -> hardware encoder (Media Foundation)

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
use windows::Win32::Graphics::Gdi::{HMONITOR, MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
use windows::Win32::Media::MediaFoundation::{IMFMediaBuffer, MFCreateSample};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    AvSetMmThreadCharacteristicsW, GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow};

use crate::encoder::{buffer_from_texture, Encoder};
use crate::shot::ShotTarget;
use crate::util::{qpc_now, scaled_size, stamped_path, Clock, Res, HNS_PER_SEC};

const RING_BUDGET_BYTES: usize = 160 * 1024 * 1024;
const RING_MIN: usize = 16;
const RING_MAX: usize = 32;
const STATS_POLL_INTERVAL: Duration = Duration::from_millis(200);
const MAX_CATCHUP_TICKS: i64 = 4;

#[derive(Default)]
pub struct Stats {
    pub encoded: AtomicU64,
    pub missed_by_capture: AtomicU64,
    pub dropped_encoder: AtomicU64,
    pub skipped_ticks: AtomicU64,
    pub shot_req: AtomicBool,
    pub idle_ms: AtomicU64,
    pub target_fps_x10: AtomicU32,
}

struct Slot {
    view: ID3D11VideoProcessorOutputView,
    buffer: IMFMediaBuffer,
    _tex: ID3D11Texture2D,
}

#[derive(Clone, Copy, Debug)]
pub enum Target {
    Monitor(usize),
    Window(isize),
}

enum WgcKind {
    Monitor,
    Window(HWND),
}

struct Wgc {
    kind: WgcKind,
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    event: HANDLE,
    last_content: (i32, i32),
}

impl Drop for Wgc {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

pub struct RunOpts {
    pub clock: Clock,
    pub fps: u32,
    pub shot: ShotTarget,
}

enum Grab {
    New { missed: u32 },
    Idle,
}

struct SendSamples(Vec<IMFMediaBuffer>);
unsafe impl Send for SendSamples {}

pub struct PacedResult {
    pub sent: u32,
    pub backlog_avg: f32,
    pub backlog_max: u64,
    pub write_avg_ms: f32,
    pub write_max_ms: f32,
    pub late: u32,
}

pub struct BenchResult {
    pub sent: u32,
    pub fps_total: f32,
    pub fps_sending: f32,
    pub encoded_before_flush: u64,
}

#[derive(Default)]
struct Pipe {
    queued: AtomicU32,
    inflight: AtomicU32,
    stat_broken: AtomicBool,
    failed: AtomicBool,
    err: Mutex<Option<String>>,
}

pub struct Capture {
    pub device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    wgc: Wgc,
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

fn pick_monitor(monitor: usize) -> Res<(IDXGIAdapter1, HMONITOR)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut n = 0usize;
        let mut a = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut o = 0u32;
            while let Ok(out) = adapter.EnumOutputs(o) {
                if n == monitor {
                    let hmon = out.GetDesc()?.Monitor;
                    return Ok((adapter, hmon));
                }
                n += 1;
                o += 1;
            }
            a += 1;
        }
    }
    Err(format!("monitor {monitor} not found").into())
}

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

unsafe fn wgc_init_common(
    device: &ID3D11Device,
    kind: WgcKind,
    item: GraphicsCaptureItem,
) -> Res<(Wgc, u32, u32)> {
    if !GraphicsCaptureSession::IsSupported()? {
        return Err("capture needs Windows 10 version 1903 or newer".into());
    }
    let size = item.Size()?;
    if size.Width < 16 || size.Height < 16 {
        return Err("the selected target has no visible area".into());
    }
    let dxgi: IDXGIDevice = device.cast()?;
    let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?;
    let d3d: IDirect3DDevice = inspectable.cast()?;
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
    let _ = session.SetIsCursorCaptureEnabled(false);
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 10_000 });
    session.StartCapture()?;
    Ok((
        Wgc {
            kind,
            _item: item,
            pool,
            session,
            event,
            last_content: (size.Width, size.Height),
        },
        size.Width as u32,
        size.Height as u32,
    ))
}

unsafe fn wgc_init_window(device: &ID3D11Device, hwnd: HWND) -> Res<(Wgc, u32, u32)> {
    if !IsWindow(Some(hwnd)).as_bool() {
        return Err("the selected window no longer exists".into());
    }
    if IsIconic(hwnd).as_bool() {
        return Err("the selected window is minimized - restore it first".into());
    }
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = interop.CreateForWindow(hwnd)?;
    wgc_init_common(device, WgcKind::Window(hwnd), item)
}

unsafe fn wgc_init_monitor(device: &ID3D11Device, hmon: HMONITOR) -> Res<(Wgc, u32, u32)> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = interop.CreateForMonitor(hmon)?;
    wgc_init_common(device, WgcKind::Monitor, item)
}

#[inline]
fn tick_to_qpc(tick: i64, t0_qpc: i64, freq: i64, fps: u32) -> i64 {
    t0_qpc + (tick as i128 * freq as i128 / fps.max(1) as i128) as i64
}

#[inline]
fn tick_to_hns(tick: i64, fps: u32) -> i64 {
    (tick as i128 * HNS_PER_SEC as i128 / fps.max(1) as i128) as i64
}

impl Capture {
    pub fn new(target: Target, max_height: Option<u32>) -> Res<Self> {
        unsafe {
            let (adapter, hmon_opt) = match target {
                Target::Monitor(i) => {
                    let (a, hmon) = pick_monitor(i)?;
                    (a, Some(hmon))
                }
                Target::Window(h) => (adapter_for_window(HWND(h as *mut _))?, None),
            };
            let (device, ctx) = create_device(&adapter)?;
            if let Ok(dxgi) = device.cast::<IDXGIDevice>() {
                match dxgi.SetGPUThreadPriority(7) {
                    Ok(()) => crate::log::log("GPU thread priority raised to 7"),
                    Err(_) => crate::log::log("GPU thread priority not raised (run as administrator to enable)"),
                }
            }

            let (wgc, src_w, src_h) = match (target, hmon_opt) {
                (Target::Monitor(_), Some(hmon)) => wgc_init_monitor(&device, hmon)?,
                (Target::Window(h), _) => wgc_init_window(&device, HWND(h as *mut _))?,
                _ => return Err("invalid capture target".into()),
            };

            let (width, height) = scaled_size(src_w, src_h, max_height);
            let scaled = (width, height) != (src_w & !1, src_h & !1);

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

            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let frame_bytes = (width as usize * height as usize * 3 / 2).max(1);
            let ring_len = (RING_BUDGET_BYTES / frame_bytes).clamp(RING_MIN, RING_MAX);
            let mut ring = Vec::with_capacity(ring_len);
            for _ in 0..ring_len {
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
                let buffer = buffer_from_texture(&tex)?;
                ring.push(Slot {
                    view: view.ok_or("no output view")?,
                    buffer,
                    _tex: tex,
                });
            }

            Ok(Self {
                device,
                ctx,
                wgc,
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

    unsafe fn convert(&self, idx: usize) -> Res<()> {
        blit(&self.vctx, &self.vp, &self.latest_view, &self.ring[idx].view)
    }

    unsafe fn grab(&mut self, timeout_ms: u32) -> Res<Grab> {
        let w = &mut self.wgc;
        if let WgcKind::Window(hwnd) = w.kind {
            if !IsWindow(Some(hwnd)).as_bool() {
                return Err("the captured window was closed".into());
            }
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
            if timeout_ms > 0 {
                WaitForSingleObject(w.event, timeout_ms);
            }
        }
        let Some(frame) = newest else { return Ok(Grab::Idle) };

        let copied: Res<()> = (|| {
            let cs = frame.ContentSize()?;
            let tex: ID3D11Texture2D = frame
                .Surface()?
                .cast::<IDirect3DDxgiInterfaceAccess>()?
                .GetInterface::<ID3D11Texture2D>()?;
            let (cw, ch) = (
                (cs.Width.max(0) as u32).min(self.src_w),
                (cs.Height.max(0) as u32).min(self.src_h),
            );
            if (cs.Width, cs.Height) != w.last_content {
                w.last_content = (cs.Width, cs.Height);
                if let Some(rtv) = self.latest_rtv.as_ref() {
                    self.ctx.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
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
            self.ctx.CopySubresourceRegion(&self.latest, 0, 0, 0, 0, &tex, 0, Some(&b));
            Ok(())
        })();
        let _ = frame.Close();
        copied?;
        Ok(Grab::New { missed })
    }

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

    pub fn benchmark(&mut self, enc: &Encoder, frames: u32) -> Res<BenchResult> {
        unsafe {
            let ring_len = self.ring.len();
            let backlog_cap = (ring_len as u64).saturating_sub(4).max(4);
            let fps = 60u32;
            let t0 = Instant::now();
            let mut sent = 0u32;
            let (mut last_enc, mut stuck_since) = (0u64, None::<Instant>);
            while sent < frames && t0.elapsed() < Duration::from_secs(30) {
                if let Some((r, e)) = enc.video_counts() {
                    if e != last_enc {
                        last_enc = e;
                        stuck_since = None;
                    }
                    if r.saturating_sub(e) >= backlog_cap {
                        if stuck_since.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(2) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                }
                if let Some(rtv) = self.latest_rtv.as_ref() {
                    let v = (sent % 255) as f32 / 255.0;
                    self.ctx.ClearRenderTargetView(rtv, &[v, 1.0 - v, 0.5, 1.0]);
                }
                let idx = sent as usize % ring_len;
                self.convert(idx)?;
                let pts = tick_to_hns(sent as i64, fps);
                let dur = tick_to_hns(sent as i64 + 1, fps) - pts;
                let s = MFCreateSample()?;
                s.AddBuffer(&self.ring[idx].buffer)?;
                s.SetSampleTime(pts)?;
                s.SetSampleDuration(dur)?;
                enc.write_video(&s)?;
                sent += 1;
            }
            let t_send = t0.elapsed().as_secs_f32().max(0.001);
            let encoded_before_flush = enc.video_counts().map(|(_, e)| e).unwrap_or(0);
            enc.finalize()?;
            let t_total = t0.elapsed().as_secs_f32().max(0.001);
            Ok(BenchResult {
                sent,
                fps_total: sent as f32 / t_total,
                fps_sending: sent as f32 / t_send,
                encoded_before_flush,
            })
        }
    }

    pub fn benchmark_paced(&mut self, enc: &Encoder, fps: u32, secs: u32) -> Res<PacedResult> {
        unsafe {
            let ring_len = self.ring.len();
            let frames = fps * secs;
            let t0 = Instant::now();
            let (mut bl_sum, mut bl_max, mut bl_n) = (0u64, 0u64, 0u64);
            let (mut w_sum, mut w_max, mut late) = (0f32, 0f32, 0u32);
            for i in 0..frames {
                let due = t0 + Duration::from_nanos((i as u128 * 1_000_000_000u128 / fps.max(1) as u128) as u64);
                loop {
                    let now = Instant::now();
                    if now >= due {
                        break;
                    }
                    let rem = due - now;
                    if rem > Duration::from_millis(2) {
                        std::thread::sleep(rem - Duration::from_millis(1));
                    } else {
                        std::hint::spin_loop();
                    }
                }
                if let Some(rtv) = self.latest_rtv.as_ref() {
                    let v = (i % 255) as f32 / 255.0;
                    self.ctx.ClearRenderTargetView(rtv, &[v, 1.0 - v, 0.5, 1.0]);
                }
                let idx = i as usize % ring_len;
                self.convert(idx)?;
                let pts = tick_to_hns(i as i64, fps);
                let dur = tick_to_hns(i as i64 + 1, fps) - pts;
                let s = MFCreateSample()?;
                s.AddBuffer(&self.ring[idx].buffer)?;
                s.SetSampleTime(pts)?;
                s.SetSampleDuration(dur)?;
                let t_w = Instant::now();
                enc.write_video(&s)?;
                let ms = t_w.elapsed().as_secs_f32() * 1000.0;
                w_sum += ms;
                w_max = w_max.max(ms);
                if Instant::now() > due + Duration::from_millis(100) {
                    late += 1;
                }
                if let Some((r, e)) = enc.video_counts() {
                    let b = r.saturating_sub(e);
                    bl_sum += b;
                    bl_max = bl_max.max(b);
                    bl_n += 1;
                }
                if t0.elapsed() > Duration::from_secs(secs as u64 + 30) {
                    return Err("the encoder stalled".into());
                }
            }
            enc.finalize()?;
            Ok(PacedResult {
                sent: frames,
                backlog_avg: bl_sum as f32 / bl_n.max(1) as f32,
                backlog_max: bl_max,
                write_avg_ms: w_sum / frames.max(1) as f32,
                write_max_ms: w_max,
                late,
            })
        }
    }

    pub fn snapshot(mut self) -> Res<(u32, u32, Vec<u8>)> {
        unsafe {
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_millis(2000) {
                if let Grab::New { .. } = self.grab(100)? {
                    return self.read_latest();
                }
            }
        }
        Err("no frame arrived (is the window minimized or protected?)".into())
    }

    pub fn run(mut self, enc: Arc<Encoder>, stop: Arc<AtomicBool>, stats: Arc<Stats>, opts: RunOpts) -> Res<()> {
        let RunOpts { clock, fps, shot } = opts;
        let fps = fps.max(1);
        let freq = clock.freq.max(1);
        let t0_qpc = clock.t0_qpc;

        let pipe = Arc::new(Pipe::default());
        let ring_len = self.ring.len();
        let max_outstanding = ring_len.saturating_sub(3).max(4) as u32;
        let samples = SendSamples(self.ring.iter().map(|s| s.buffer.clone()).collect());
        stats.target_fps_x10.store(fps * 10, Ordering::Relaxed);

        std::thread::scope(|scope| -> Res<()> {
            let queue_cap = (max_outstanding as usize * 2).max(16);
            let (tx, rx) = sync_channel::<(usize, i64, i64)>(queue_cap);
            {
                let (enc, pipe) = (enc.clone(), pipe.clone());
                scope.spawn(move || submit_loop(rx, samples, enc, pipe));
            }

            unsafe {
                let mut task = 0u32;
                let _ = AvSetMmThreadCharacteristicsW(windows::core::w!("Capture"), &mut task);
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);

                let mut next_tick: i64 = 0;
                let mut next_slot = 0usize;
                let mut last_idx: Option<usize> = None;
                let mut have_picture = false;
                let mut dirty = false;
                let mut shot_wait: Option<Instant> = None;
                let mut last_new = Instant::now();

                let mut tele_at = Instant::now();
                let (mut tele_seen, mut tele_reused, mut tele_overflow) = (0u32, 0u32, 0u64);
                let (mut tele_missed0, mut tele_sent0, mut tele_skip0) = (0u64, 0u64, 0u64);

                let outstanding = || {
                    let inflight = if pipe.stat_broken.load(Ordering::Relaxed) {
                        0
                    } else {
                        pipe.inflight.load(Ordering::Relaxed)
                    };
                    pipe.queued.load(Ordering::Relaxed) + inflight
                };

                while !stop.load(Ordering::Relaxed) {
                    if pipe.failed.load(Ordering::Relaxed) {
                        let msg = pipe
                            .err
                            .lock()
                            .ok()
                            .and_then(|mut g| g.take())
                            .unwrap_or_else(|| "encoder failed".into());
                        return Err(msg.into());
                    }

                    let now_qpc = qpc_now();
                    let due_qpc = tick_to_qpc(next_tick, t0_qpc, freq, fps);
                    let wait_ms = if !have_picture {
                        100
                    } else if due_qpc <= now_qpc {
                        0
                    } else {
                        let rem_ms = ((due_qpc - now_qpc) * 1000 / freq) as u64;
                        rem_ms.clamp(1, 100) as u32
                    };

                    if let Grab::New { missed } = self.grab(wait_ms)? {
                        have_picture = true;
                        dirty = true;
                        last_new = Instant::now();
                        stats.missed_by_capture.fetch_add(missed as u64, Ordering::Relaxed);
                        tele_seen += 1;
                    }
                    stats.idle_ms.store(last_new.elapsed().as_millis() as u64, Ordering::Relaxed);

                    if stats.shot_req.load(Ordering::Relaxed) {
                        if have_picture {
                            stats.shot_req.store(false, Ordering::Relaxed);
                            shot_wait = None;
                            match self.read_latest() {
                                Ok((w, h, data)) => {
                                    crate::shot::save_async(stamped_path(&shot.dir, &shot.prefix, "png"), w, h, data)
                                }
                                Err(e) => crate::session::note(format!("Screenshot failed: {e}")),
                            }
                        } else if shot_wait.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(2) {
                            stats.shot_req.store(false, Ordering::Relaxed);
                            shot_wait = None;
                            crate::session::note("Screenshot failed: nothing has been captured yet.".into());
                        }
                    }

                    if !have_picture {
                        continue;
                    }

                    let spin_guard = (freq * 3) / 2000;
                    loop {
                        let now = qpc_now();
                        let target = tick_to_qpc(next_tick, t0_qpc, freq, fps);
                        if now >= target {
                            break;
                        }
                        if target - now > spin_guard || stop.load(Ordering::Relaxed) {
                            break;
                        }
                        std::hint::spin_loop();
                    }

                    let now_qpc = qpc_now();
                    let due_qpc = tick_to_qpc(next_tick, t0_qpc, freq, fps);
                    if now_qpc < due_qpc {
                        continue;
                    }

                    let latest_due_tick = ((now_qpc - t0_qpc) as i128 * fps as i128 / freq as i128) as i64;
                    if latest_due_tick > next_tick + MAX_CATCHUP_TICKS {
                        let skipped = (latest_due_tick - next_tick - MAX_CATCHUP_TICKS) as u64;
                        stats.skipped_ticks.fetch_add(skipped, Ordering::Relaxed);
                        next_tick = latest_due_tick - MAX_CATCHUP_TICKS;
                    }

                    let idx = match (dirty, last_idx) {
                        (false, Some(i)) => {
                            tele_reused += 1;
                            i
                        }
                        _ => {
                            let i = next_slot % ring_len;
                            self.convert(i)?;
                            next_slot += 1;
                            dirty = false;
                            last_idx = Some(i);
                            i
                        }
                    };

                    let pts = tick_to_hns(next_tick, fps);
                    let dur = tick_to_hns(next_tick + 1, fps) - pts;

                    if outstanding() >= max_outstanding {
                        tele_overflow += 1;
                    }

                    pipe.queued.fetch_add(1, Ordering::Relaxed);
                    if tx.try_send((idx, pts, dur)).is_ok() {
                        stats.encoded.fetch_add(1, Ordering::Relaxed);
                    } else {
                        pipe.queued.fetch_sub(1, Ordering::Relaxed);
                        stats.dropped_encoder.fetch_add(1, Ordering::Relaxed);
                    }
                    next_tick += 1;

                    if tele_at.elapsed() >= Duration::from_secs(5) {
                        let secs = tele_at.elapsed().as_secs_f32();
                        let (missed, sent, skipped) = (
                            stats.missed_by_capture.load(Ordering::Relaxed),
                            stats.encoded.load(Ordering::Relaxed),
                            stats.skipped_ticks.load(Ordering::Relaxed),
                        );
                        crate::log::log(&format!(
                            "capture: {} new pictures ({:.0}/s) | sent {} frames ({:.1}/s, {} repeats, {} soft-backlog) | missed +{} skipped ticks +{}",
                            tele_seen,
                            tele_seen as f32 / secs,
                            sent - tele_sent0,
                            (sent - tele_sent0) as f32 / secs,
                            tele_reused,
                            tele_overflow,
                            missed - tele_missed0,
                            skipped - tele_skip0,
                        ));
                        tele_at = Instant::now();
                        (tele_seen, tele_reused, tele_overflow) = (0, 0, 0);
                        (tele_missed0, tele_sent0, tele_skip0) = (missed, sent, skipped);
                    }
                }
            }
            drop(tx);
            Ok(())
        })
    }
}

unsafe fn blit(
    vctx: &ID3D11VideoContext,
    vp: &ID3D11VideoProcessor,
    input: &ID3D11VideoProcessorInputView,
    output: &ID3D11VideoProcessorOutputView,
) -> Res<()> {
    let stream = D3D11_VIDEO_PROCESSOR_STREAM {
        Enable: true.into(),
        OutputIndex: 0,
        InputFrameOrField: 0,
        PastFrames: 0,
        FutureFrames: 0,
        ppPastSurfaces: std::ptr::null_mut(),
        pInputSurface: ManuallyDrop::new(Some(input.clone())),
        ppFutureSurfaces: std::ptr::null_mut(),
        ppPastSurfacesRight: std::ptr::null_mut(),
        pInputSurfaceRight: ManuallyDrop::new(None),
        ppFutureSurfacesRight: std::ptr::null_mut(),
    };
    let mut streams = [stream];
    let r = vctx.VideoProcessorBlt(vp, output, 0, &streams);
    ManuallyDrop::drop(&mut streams[0].pInputSurface);
    r?;
    Ok(())
}

fn submit_loop(rx: Receiver<(usize, i64, i64)>, samples: SendSamples, enc: Arc<Encoder>, pipe: Arc<Pipe>) {
    use std::sync::mpsc::RecvTimeoutError;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let mut task = 0u32;
        let _ = AvSetMmThreadCharacteristicsW(windows::core::w!("Capture"), &mut task);
    }
    let samples = samples.0;
    let mut last_encoded = 0u64;
    let mut progress_at = Instant::now();
    let mut received_at_progress = 0u64;
    let mut last_stat_poll = Instant::now();
    let mut last_log = Instant::now();
    let (mut writes, mut write_sum, mut write_max) = (0u32, 0u64, 0u32);

    loop {
        let job = match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(j) => Some(j),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if let Some((idx, pts, dur)) = job {
            let t_write = Instant::now();
            let r = unsafe {
                MFCreateSample().and_then(|s| {
                    s.AddBuffer(&samples[idx])?;
                    s.SetSampleTime(pts)?;
                    s.SetSampleDuration(dur)?;
                    Ok(s)
                })
            }
            .map_err(|e| e.to_string())
            .and_then(|s| enc.write_video(&s).map_err(|e| e.to_string()));
            let us = t_write.elapsed().as_micros().min(u32::MAX as u128) as u32;
            writes += 1;
            write_sum += us as u64;
            write_max = write_max.max(us);
            pipe.queued.fetch_sub(1, Ordering::Relaxed);
            if let Err(e) = r {
                if let Ok(mut g) = pipe.err.lock() {
                    *g = Some(e);
                }
                pipe.failed.store(true, Ordering::Relaxed);
                break;
            }
        }

        if last_stat_poll.elapsed() >= STATS_POLL_INTERVAL {
            last_stat_poll = Instant::now();
            if let Some((received, encoded)) = enc.video_counts() {
                let inflight = received.saturating_sub(encoded);
                if encoded != last_encoded || inflight == 0 {
                    if encoded != last_encoded && pipe.stat_broken.swap(false, Ordering::Relaxed) {
                        crate::log::log("encoder statistics are advancing again; using them for flow control");
                    }
                    last_encoded = encoded;
                    progress_at = Instant::now();
                    received_at_progress = received;
                }
                if !pipe.stat_broken.load(Ordering::Relaxed)
                    && progress_at.elapsed() > Duration::from_millis(3000)
                    && received.saturating_sub(received_at_progress) >= 10
                {
                    pipe.stat_broken.store(true, Ordering::Relaxed);
                    crate::log::log(&format!(
                        "encoder statistics are not advancing (received {received}, encoded {encoded}); ignoring them"
                    ));
                }
                pipe.inflight
                    .store(inflight.min(u32::MAX as u64) as u32, Ordering::Relaxed);
                if last_log.elapsed() >= Duration::from_secs(5) {
                    last_log = Instant::now();
                    let n = writes.max(1) as f32;
                    crate::log::log(&format!(
                        "encoder: {} | WriteSample {:.2} ms avg (max {:.1}) over {writes} frames | queued {}, backlog ignored: {}",
                        enc.video_stats_text(),
                        write_sum as f32 / n / 1000.0,
                        write_max as f32 / 1000.0,
                        pipe.queued.load(Ordering::Relaxed),
                        pipe.stat_broken.load(Ordering::Relaxed),
                    ));
                    (writes, write_sum, write_max) = (0, 0, 0);
                }
            }
        }
    }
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
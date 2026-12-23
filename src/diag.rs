//! Hardware report: what this PC's GPU / driver / encoders can do.
//! Attach it to bug reports (`flashrec-cli --diagnose`, or "Hardware report" in the window).

use std::fmt::Write as _;
use std::path::PathBuf;

use windows::core::{Interface, PWSTR};
use windows::Graphics::Capture::GraphicsCaptureSession;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

use crate::capture::{adapter_name, create_device_info, fl_name, make_tex, Capture, Target};
use crate::encoder::{Encoder, VideoParams};

unsafe fn hw_encoders(subtype: windows::core::GUID) -> Vec<String> {
    let out = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut n = 0u32;
    let r = MFTEnumEx(
        MFT_CATEGORY_VIDEO_ENCODER,
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
        None,
        Some(&out),
        &mut list,
        &mut n,
    );
    let mut names = Vec::new();
    if r.is_err() || list.is_null() {
        return names;
    }
    for i in 0..n as usize {
        if let Some(act) = std::ptr::read(list.add(i)) {
            let mut pw = PWSTR::null();
            let mut len = 0u32;
            if act
                .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pw, &mut len)
                .is_ok()
                && !pw.is_null()
            {
                names.push(pw.to_string().unwrap_or_default());
                CoTaskMemFree(Some(pw.0 as *const _));
            } else {
                names.push("(unnamed encoder)".into());
            }
        }
    }
    CoTaskMemFree(Some(list as *const _));
    names
}

fn ok_or<T, E: std::fmt::Display>(r: Result<T, E>) -> String {
    match r {
        Ok(_) => "OK".into(),
        Err(e) => format!("FAILED - {e}"),
    }
}

pub fn report() -> String {
    let mut o = String::new();
    let _ = writeln!(o, "flashrec {} hardware report", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(o, "OS: {}", crate::log::os_description());
    let _ = writeln!(
        o,
        "Window capture (Windows Graphics Capture): {}",
        match GraphicsCaptureSession::IsSupported() {
            Ok(true) => "supported".to_string(),
            Ok(false) => "NOT supported (needs Windows 10 1903+)".to_string(),
            Err(e) => format!("unknown ({e})"),
        }
    );
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);

        match CreateDXGIFactory1::<IDXGIFactory1>() {
            Err(e) => {
                let _ = writeln!(o, "DXGI factory: FAILED - {e}");
            }
            Ok(factory) => {
                let mut a = 0u32;
                while let Ok(adapter) = factory.EnumAdapters1(a) {
                    let desc = adapter.GetDesc1().ok();
                    let driver = adapter
                        .CheckInterfaceSupport(&IDXGIDevice::IID)
                        .map(|v| {
                            format!(
                                "{}.{}.{}.{}",
                                (v >> 48) & 0xffff,
                                (v >> 32) & 0xffff,
                                (v >> 16) & 0xffff,
                                v & 0xffff
                            )
                        })
                        .unwrap_or_else(|_| "unknown".into());
                    let mut outputs = 0;
                    while adapter.EnumOutputs(outputs).is_ok() {
                        outputs += 1;
                    }
                    let _ = writeln!(
                        o,
                        "\nAdapter {a}: {}  (vendor 0x{:04x}, {} MB dedicated, driver {driver}, {outputs} display(s){})",
                        adapter_name(&adapter),
                        desc.as_ref().map(|d| d.VendorId).unwrap_or(0),
                        desc.as_ref().map(|d| d.DedicatedVideoMemory / (1024 * 1024)).unwrap_or(0),
                        if desc.as_ref().map(|d| d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0).unwrap_or(false) {
                            ", SOFTWARE adapter"
                        } else {
                            ""
                        }
                    );

                    match create_device_info(&adapter) {
                        Err(e) => {
                            let _ = writeln!(o, "  D3D11 device: {e}");
                        }
                        Ok((dev, _ctx, level, what)) => {
                            let _ = writeln!(o, "  D3D11 device: OK, feature level {} ({what})", fl_name(level));
                            match dev.cast::<ID3D11VideoDevice>() {
                                Err(e) => {
                                    let _ = writeln!(o, "  Video processor: FAILED - no ID3D11VideoDevice ({e})");
                                }
                                Ok(vdev) => {
                                    let cd = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                                        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                                        InputWidth: 1920,
                                        InputHeight: 1080,
                                        OutputWidth: 1920,
                                        OutputHeight: 1080,
                                        Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                                        ..Default::default()
                                    };
                                    match vdev.CreateVideoProcessorEnumerator(&cd) {
                                        Err(e) => {
                                            let _ = writeln!(o, "  Video processor: FAILED - enumerator ({e})");
                                        }
                                        Ok(venum) => {
                                            let fmt = |f: DXGI_FORMAT| match venum.CheckVideoProcessorFormat(f) {
                                                Ok(v) => format!("input={} output={}", v & 1 != 0, v & 2 != 0),
                                                Err(e) => format!("error {e}"),
                                            };
                                            let _ = writeln!(
                                                o,
                                                "  Video processor: enumerator OK; BGRA {}; NV12 {}; create: {}",
                                                fmt(DXGI_FORMAT_B8G8R8A8_UNORM),
                                                fmt(DXGI_FORMAT_NV12),
                                                ok_or(vdev.CreateVideoProcessor(&venum, 0))
                                            );
                                        }
                                    }
                                }
                            }
                            for (name, bind) in [
                                (
                                    "render-target + shader",
                                    (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                                ),
                                ("render-target", D3D11_BIND_RENDER_TARGET.0 as u32),
                                ("plain", 0u32),
                            ] {
                                let _ = writeln!(
                                    o,
                                    "  NV12 texture ({name}): {}",
                                    ok_or(make_tex(&dev, 1920, 1080, DXGI_FORMAT_NV12, bind))
                                );
                            }
                        }
                    }
                    a += 1;
                }
                if a == 0 {
                    let _ = writeln!(o, "\nNo graphics adapters found.");
                }
            }
        }

        let _ = writeln!(o, "\nHardware encoders (Media Foundation):");
        for (name, sub) in [("H.264", MFVideoFormat_H264), ("HEVC", MFVideoFormat_HEVC)] {
            let list = hw_encoders(sub);
            let _ = writeln!(
                o,
                "  {name}: {}",
                if list.is_empty() {
                    "none found".to_string()
                } else {
                    list.join(", ")
                }
            );
        }
        let _ = MFShutdown();
    }
    o
}

/// Write the report to `%APPDATA%\flashrec\diagnostics.txt` and return its path.
pub fn write_report() -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var("APPDATA").ok()?)
        .join("flashrec")
        .join("diagnostics.txt");
    std::fs::create_dir_all(p.parent()?).ok()?;
    std::fs::write(&p, report()).ok()?;
    Some(p)
}

/// Encoder speed test: how many frames per second does the conversion + hardware encoder path sustain on this
/// PC, independent of the screen and of any game? Takes about 10-20 seconds.
pub fn speed_test() -> String {
    let mut o = String::new();
    let _ = writeln!(
        o,
        "flashrec {} encoder speed test (synthetic frames, same path as a recording)",
        env!("CARGO_PKG_VERSION")
    );
    let _ = writeln!(o, "OS: {}", crate::log::os_description());
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    }
    let tmp = std::env::temp_dir().join("flashrec_speedtest.mp4");
    let tmp_s = tmp.to_string_lossy().to_string();
    for (label, max_h) in [("native size", None), ("720p", Some(720u32))] {
        // 1) flat out
        let flat = (|| -> crate::util::Res<String> {
            let mut cap = Capture::new(Target::Monitor(0), max_h)?;
            let vp = VideoParams {
                width: cap.width,
                height: cap.height,
                fps: 60,
                bitrate_bps: 12_000_000,
                hevc: false,
            };
            let enc = Encoder::new(&cap.device, &tmp_s, &vp, None)?;
            let r = cap.benchmark(&enc, 180)?;
            Ok(format!(
                "{label} ({}x{}): flat out, the encoder sustains {:.0} fps ({} frames)",
                cap.width, cap.height, r.fps_total, r.sent
            ))
        })();
        let _ = match flat {
            Ok(l) => writeln!(o, "  {l}"),
            Err(e) => writeln!(o, "  {label}: flat-out test FAILED - {e}"),
        };
        // 2) a steady 60 fps for 4 s, like a recording
        let paced = (|| -> crate::util::Res<String> {
            let mut cap = Capture::new(Target::Monitor(0), max_h)?;
            let vp = VideoParams {
                width: cap.width,
                height: cap.height,
                fps: 60,
                bitrate_bps: 12_000_000,
                hevc: false,
            };
            let enc = Encoder::new(&cap.device, &tmp_s, &vp, None)?;
            let p = cap.benchmark_paced(&enc, 60, 4)?;
            Ok(format!(
                "{label}: at a steady 60 fps for 4 s: {:.1} frames inside the encoder on average (max {}), each write {:.1} ms on average (max {:.0} ms), {} of {} frames late",
                p.backlog_avg, p.backlog_max, p.write_avg_ms, p.write_max_ms, p.late, p.sent
            ))
        })();
        let _ = match paced {
            Ok(l) => writeln!(o, "  {l}"),
            Err(e) => writeln!(o, "  {label}: steady 60 fps test FAILED - {e}"),
        };
    }
    let _ = std::fs::remove_file(&tmp);
    unsafe {
        let _ = MFShutdown();
    }
    let _ = writeln!(
        o,
        "\nA recording at 60 fps needs the encoder to sustain at least 60 fps here."
    );
    o
}

/// Run the speed test and write it to `%APPDATA%\flashrec\speedtest.txt`.
pub fn write_speed_test() -> Option<PathBuf> {
    let text = speed_test();
    crate::log::log(&text);
    let p = PathBuf::from(std::env::var("APPDATA").ok()?)
        .join("flashrec")
        .join("speedtest.txt");
    std::fs::create_dir_all(p.parent()?).ok()?;
    std::fs::write(&p, text).ok()?;
    Some(p)
}

/// Write `text` to `%APPDATA%\\flashrec\\<name>` and return the path.
pub fn save_text(name: &str, text: &str) -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var("APPDATA").ok()?)
        .join("flashrec")
        .join(name);
    std::fs::create_dir_all(p.parent()?).ok()?;
    std::fs::write(&p, text).ok()?;
    Some(p)
}

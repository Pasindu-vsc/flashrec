//! Screenshots: a GPU->CPU readback of the latest captured frame, encoded to PNG by
//! Windows' built-in imaging component (WIC) - no extra dependencies.

use windows::core::HSTRING;
use windows::Win32::Foundation::GENERIC_WRITE;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::IPropertyBag2;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

use crate::session::note;
use crate::util::Res;

/// Where screenshots go.
#[derive(Clone)]
pub struct ShotTarget {
    pub dir: String,
    pub prefix: String,
}

/// BGRX pixels (top-down, tightly packed rows of `w*4` bytes) -> PNG file.
pub fn save_png(path: &str, w: u32, h: u32, bgra: &[u8]) -> Res<()> {
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0)?;
        let enc = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame: Option<IWICBitmapFrameEncode> = None;
        let mut props: Option<IPropertyBag2> = None;
        enc.CreateNewFrame(&mut frame, &mut props)?;
        let frame = frame.ok_or("no WIC frame")?;
        frame.Initialize(props.as_ref())?;
        frame.SetSize(w, h)?;
        // The PNG encoder only takes 32bppBGRA natively (asking for 32bppBGR silently switches it to
        // 24 bpp, which garbles 4-byte pixels). Force alpha opaque so a stray 0 cannot make it see-through.
        let mut fmt = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut fmt)?;
        if fmt != GUID_WICPixelFormat32bppBGRA {
            return Err("the PNG encoder did not accept 32-bit BGRA pixels".into());
        }
        let mut pixels = bgra.to_vec();
        for i in (3..pixels.len()).step_by(4) {
            pixels[i] = 255;
        }
        frame.WritePixels(h, w * 4, &pixels)?;
        frame.Commit()?;
        enc.Commit()?;
    }
    Ok(())
}

/// Encode on a helper thread so the capture thread never waits for the PNG compressor.
pub fn save_async(path: String, w: u32, h: u32, data: Vec<u8>) {
    std::thread::spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        match save_png(&path, w, h, &data) {
            Ok(()) => note(format!("Screenshot saved: {path}")),
            Err(e) => note(format!("Screenshot failed: {e}")),
        }
    });
}

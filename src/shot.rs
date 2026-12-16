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
        // "32bppBGR" ignores the alpha byte, so a stray 0 alpha cannot make a see-through PNG.
        let mut fmt = GUID_WICPixelFormat32bppBGR;
        frame.SetPixelFormat(&mut fmt)?;
        frame.WritePixels(h, w * 4, bgra)?;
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

//! System-audio capture (WASAPI loopback of the default output device).
//!
//! Timestamps come from the same QPC clock as the video path. Loopback delivers
//! no packets while nothing is playing, so gaps are filled with silence to keep
//! audio and video aligned.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED};

use crate::encoder::{AudioParams, Encoder};
use crate::util::{Clock, Res, HNS_PER_SEC};

#[derive(Clone, Copy, PartialEq)]
enum Sample {
    F32,
    I16,
}

struct Loopback {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    channels: usize,
    kind: Sample,
    rate: u32,
}

impl Loopback {
    fn open() -> Res<Self> {
        unsafe {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
            let fmt = client.GetMixFormat()?;
            let f = std::ptr::read_unaligned(fmt);
            let (tag, bits, channels, rate) = (
                f.wFormatTag as u32,
                f.wBitsPerSample,
                f.nChannels as usize,
                f.nSamplesPerSec,
            );
            let kind = if tag == WAVE_FORMAT_EXTENSIBLE {
                let ext = std::ptr::read_unaligned(fmt as *const WAVEFORMATEXTENSIBLE);
                let sub = ext.SubFormat;
                if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
                    Sample::F32
                } else if bits == 16 {
                    Sample::I16
                } else {
                    CoTaskMemFree(Some(fmt as *const _));
                    return Err("unsupported audio mix format".into());
                }
            } else if tag == 3 && bits == 32 {
                Sample::F32
            } else if tag == 1 && bits == 16 {
                Sample::I16
            } else {
                CoTaskMemFree(Some(fmt as *const _));
                return Err("unsupported audio mix format".into());
            };
            // 200 ms buffer, we poll every few ms.
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                2_000_000,
                0,
                fmt,
                None,
            )?;
            CoTaskMemFree(Some(fmt as *const _));
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self {
                client,
                capture,
                channels,
                kind,
                rate,
            })
        }
    }
}

/// Query the default output format so the encoder can be configured before recording starts.
pub fn probe() -> Res<AudioParams> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let l = Loopback::open()?;
    let rate = l.rate;
    unsafe {
        let _ = l.client.Stop();
    }
    if rate != 48_000 && rate != 44_100 {
        return Err(format!("output device runs at {rate} Hz; set it to 48000 or 44100 Hz").into());
    }
    Ok(AudioParams {
        sample_rate: rate,
        channels: 2,
    })
}

pub fn run(enc: Arc<Encoder>, clock: Clock, params: AudioParams, stop: Arc<AtomicBool>) -> Res<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let rate = params.sample_rate;
    let hns_per_frame = |frames: i64| frames * HNS_PER_SEC / rate as i64;

    let mut lb = Loopback::open().ok();
    // Next timestamp we expect to write (100 ns units since start).
    let mut expected: i64 = clock.now_hns().max(0);
    let mut pcm: Vec<i16> = Vec::with_capacity(rate as usize / 10 * 2);
    let mut last_retry = std::time::Instant::now();

    let write_silence = |expected: &mut i64, until: i64| {
        // Chunks of at most 100 ms.
        while *expected < until {
            let frames = (((until - *expected) * rate as i64 / HNS_PER_SEC).min(rate as i64 / 10)) as usize;
            if frames == 0 {
                break;
            }
            let z = vec![0i16; frames * 2];
            let _ = enc.write_audio(&z, *expected, rate);
            *expected += hns_per_frame(frames as i64);
        }
    };

    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(5));

        // Device vanished (headphones unplugged etc.)? Try to re-open now and then.
        if lb.is_none() && last_retry.elapsed() > Duration::from_millis(500) {
            last_retry = std::time::Instant::now();
            lb = Loopback::open().ok().filter(|l| l.rate == rate);
        }

        let mut got_data = false;
        if let Some(l) = lb.as_ref() {
            let mut failed = false;
            unsafe {
                loop {
                    let n = match l.capture.GetNextPacketSize() {
                        Ok(n) => n,
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    };
                    if n == 0 {
                        break;
                    }
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    let mut qpc = 0u64;
                    if l.capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))
                        .is_err()
                    {
                        failed = true;
                        break;
                    }
                    got_data = true;
                    let pkt_ts = qpc as i64 - clock.t0_hns();
                    // Packet is later than what we have: fill the hole with silence.
                    if pkt_ts > expected + 150_000 {
                        write_silence(&mut expected, pkt_ts);
                    }

                    pcm.clear();
                    let n = frames as usize;
                    if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                        pcm.resize(n * 2, 0);
                    } else {
                        let ch = l.channels.max(1);
                        match l.kind {
                            Sample::F32 => {
                                let s = std::slice::from_raw_parts(data as *const f32, n * ch);
                                for fr in s.chunks_exact(ch) {
                                    let (a, b) = (fr[0], if ch > 1 { fr[1] } else { fr[0] });
                                    pcm.push((a.clamp(-1.0, 1.0) * 32767.0) as i16);
                                    pcm.push((b.clamp(-1.0, 1.0) * 32767.0) as i16);
                                }
                            }
                            Sample::I16 => {
                                let s = std::slice::from_raw_parts(data as *const i16, n * ch);
                                for fr in s.chunks_exact(ch) {
                                    pcm.push(fr[0]);
                                    pcm.push(if ch > 1 { fr[1] } else { fr[0] });
                                }
                            }
                        }
                    }
                    let _ = l.capture.ReleaseBuffer(frames);
                    let _ = enc.write_audio(&pcm, expected, rate);
                    expected += hns_per_frame(n as i64);
                }
            }
            if failed {
                lb = None;
                last_retry = std::time::Instant::now();
            }
        }

        // Nothing playing (or no device): keep the audio track flowing with silence.
        if !got_data {
            let now = clock.now_hns();
            if now - expected > 400_000 {
                write_silence(&mut expected, now - 100_000);
            }
        }
    }
    if let Some(l) = lb {
        unsafe {
            let _ = l.client.Stop();
        }
    }
    Ok(())
}

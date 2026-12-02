#![allow(unsafe_op_in_unsafe_fn)]
//! System audio redirection: WASAPI loopback of the default render device -> RDPSND (PCM).

use crate::audio::{Converter, f32_from_bytes, i16_to_f32};
use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_rdpsnd::server::{NegotiatedFormat, RdpsndError, RdpsndServerHandler, RdpsndServerMessage};
use ironrdp_server::{ServerEvent, ServerEventSender, SoundServerFactory};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;

pub struct AudioFactory {
    sender: Option<UnboundedSender<ServerEvent>>,
}

impl AudioFactory {
    pub fn new() -> Self {
        Self { sender: None }
    }
}

impl ServerEventSender for AudioFactory {
    fn set_sender(&mut self, s: UnboundedSender<ServerEvent>) {
        self.sender = Some(s);
    }
}

impl SoundServerFactory for AudioFactory {
    fn build_backend(&self) -> Box<dyn RdpsndServerHandler> {
        Box::new(Audio {
            sender: self.sender.clone(),
            formats: [44100u32, 48000, 22050]
                .iter()
                .map(|&rate| AudioFormat {
                    format: WaveFormat::PCM,
                    n_channels: 2,
                    n_samples_per_sec: rate,
                    n_avg_bytes_per_sec: rate * 4,
                    n_block_align: 4,
                    bits_per_sample: 16,
                    data: None,
                })
                .collect(),
            stop: Arc::new(AtomicBool::new(false)),
        })
    }
}

#[derive(Debug)]
struct Audio {
    sender: Option<UnboundedSender<ServerEvent>>,
    formats: Vec<AudioFormat>,
    stop: Arc<AtomicBool>,
}

impl RdpsndServerHandler for Audio {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat> {
        common.iter().find(|f| {
            let f = f.format();
            f.format == WaveFormat::PCM && f.n_channels == 2 && f.bits_per_sample == 16
        })
    }

    fn start(&mut self, format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        let rate = format.format().n_samples_per_sec;
        let Some(sender) = self.sender.clone() else { return Ok(()) };
        self.stop.store(false, Ordering::SeqCst);
        let stop = self.stop.clone();
        std::thread::Builder::new()
            .name("glasshouse-audio".into())
            .spawn(move || {
                if let Err(e) = unsafe { capture_loop(rate, sender, stop) } {
                    warn!("audio capture stopped: {e}");
                }
            })
            .map_err(|e| Box::new(e) as Box<dyn RdpsndError>)?;
        Ok(())
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

unsafe fn capture_loop(out_rate: u32, tx: UnboundedSender<ServerEvent>, stop: Arc<AtomicBool>) -> windows::core::Result<()> {
    CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    let r = capture_inner(out_rate, &tx, &stop);
    CoUninitialize();
    r
}

unsafe fn capture_inner(out_rate: u32, tx: &UnboundedSender<ServerEvent>, stop: &AtomicBool) -> windows::core::Result<()> {
    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
    let fmt = client.GetMixFormat()?;
    let (channels, rate, bits) = ((*fmt).nChannels as usize, (*fmt).nSamplesPerSec, (*fmt).wBitsPerSample);
    info!(channels, rate, bits, out_rate, "audio loopback started");
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, 2_000_000, 0, fmt, None)?;
    let cap: IAudioCaptureClient = client.GetService()?;
    client.Start()?;
    let mut conv = Converter::new(channels, rate, out_rate);
    let started = Instant::now();
    let mut pending: Vec<u8> = Vec::new();
    // ~20 ms per wave
    let wave_bytes = (out_rate as usize / 50) * 4;
    while !stop.load(Ordering::SeqCst) && !tx.is_closed() {
        std::thread::sleep(Duration::from_millis(10));
        loop {
            let n = cap.GetNextPacketSize()?;
            if n == 0 {
                break;
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            let samples = frames as usize * channels;
            let f: Vec<f32> = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                vec![0.0; samples]
            } else if bits == 32 {
                f32_from_bytes(std::slice::from_raw_parts(data, samples * 4))
            } else {
                i16_to_f32(std::slice::from_raw_parts(data, samples * 2))
            };
            cap.ReleaseBuffer(frames)?;
            pending.extend_from_slice(&conv.process(&f));
            while pending.len() >= wave_bytes {
                let chunk: Vec<u8> = pending.drain(..wave_bytes).collect();
                let ts = started.elapsed().as_millis() as u32;
                if tx.send(ServerEvent::Rdpsnd(RdpsndServerMessage::Wave(chunk, ts))).is_err() {
                    return Ok(());
                }
            }
        }
    }
    let _ = client.Stop();
    Ok(())
}

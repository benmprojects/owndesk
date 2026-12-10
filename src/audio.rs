//! Sound from the PC, as Opus for the viewer's WebRTC audio track.
//!
//! A screen gets everything the PC plays (loopback on the default output). An
//! app window gets only that app's sound (process loopback, Windows 10 2004
//! and later), including its child processes, so a browser's audio process
//! counts. The PC keeps playing as usual. Capture runs only while the viewer
//! has sound turned on.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tokio::sync::mpsc;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    ActivateAudioInterfaceAsync, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{HRESULT, IUnknown, Interface, implement};

const RATE: u32 = 48_000;
const CHANNELS: usize = 2;
/// One Opus packet: 20 ms.
const FRAME: usize = (RATE as usize / 50) * CHANNELS;
/// More than this much sound waiting means we fell behind: drop the oldest.
const MOST_WAITING: usize = FRAME * 6;

/// Whose sound to capture.
#[derive(Clone, Copy, Debug)]
pub enum Target {
    /// Everything the PC plays.
    Everything,
    /// One process and its children.
    Process(u32),
}

/// The process that owns a window.
pub fn window_process(hwnd: usize) -> u32 {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid)) };
    pid
}

/// A running capture; stops when dropped.
pub struct Capture {
    stop: Arc<AtomicBool>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Starts capturing `target`; Opus packets (20 ms each) arrive on the receiver.
/// Fails at once if the sound can't be opened.
pub fn start(target: Target) -> Result<(Capture, mpsc::Receiver<Vec<u8>>)> {
    let (packets, receiver) = mpsc::channel(50);
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = Arc::clone(&stop);
    let (ready, started) = std_mpsc::channel::<Result<()>>();
    std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            let outcome = run(target, &packets, &stopping, &ready);
            if let Err(e) = outcome {
                let _ = ready.send(Err(anyhow!("{e:#}")));
                eprintln!("sound capture ended: {e:#}");
            }
            unsafe { CoUninitialize() };
        })?;
    match started.recv_timeout(Duration::from_secs(8)) {
        Ok(Ok(())) => Ok((Capture { stop }, receiver)),
        Ok(Err(e)) => Err(e),
        Err(_) => {
            stop.store(true, Ordering::SeqCst);
            bail!("the PC's sound did not start in time")
        }
    }
}

/// 48 kHz stereo 32-bit float.
fn format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
        nChannels: CHANNELS as u16,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * (CHANNELS as u32) * 4,
        nBlockAlign: (CHANNELS as u16) * 4,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

fn run(target: Target, packets: &mpsc::Sender<Vec<u8>>, stop: &AtomicBool, ready: &std_mpsc::Sender<Result<()>>) -> Result<()> {
    let client = match target {
        Target::Everything => unsafe {
            let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let speaker = devices.GetDefaultAudioEndpoint(eRender, eConsole).context("this PC has no sound output")?;
            speaker.Activate::<IAudioClient>(CLSCTX_ALL, None)?
        },
        Target::Process(pid) => process_client(pid)?,
    };
    let format = format();
    let event = unsafe { CreateEventW(None, false, false, None)? };
    let _event = Handle(event);
    let capture: IAudioCaptureClient = unsafe {
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                2_000_000, // a 200 ms buffer, in 100 ns units
                0,
                &format,
                None,
            )
            .context("could not open the PC's sound")?;
        client.SetEventHandle(event)?;
        let capture = client.GetService::<IAudioCaptureClient>()?;
        client.Start()?;
        capture
    };
    let mut encoder = opus::Encoder::new(RATE, opus::Channels::Stereo, opus::Application::Audio)?;
    encoder.set_bitrate(opus::Bitrate::Bits(128_000))?;
    let _ = encoder.set_inband_fec(true);
    let _ = encoder.set_packet_loss_perc(5);
    let _ = ready.send(Ok(()));

    let mut waiting: VecDeque<f32> = VecDeque::with_capacity(FRAME * 8);
    let mut frame = vec![0f32; FRAME];
    let mut packet = vec![0u8; 4000];
    let mut next = Instant::now() + Duration::from_millis(20);
    while !stop.load(Ordering::SeqCst) && !packets.is_closed() {
        let _ = unsafe { WaitForSingleObject(event, 5) } == WAIT_OBJECT_0;
        // Take everything the PC has played since last time.
        loop {
            let size = unsafe { capture.GetNextPacketSize()? };
            if size == 0 {
                break;
            }
            let mut data = std::ptr::null_mut::<u8>();
            let mut frames = 0u32;
            let mut flags = 0u32;
            unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)? };
            let count = frames as usize * CHANNELS;
            if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                waiting.extend(std::iter::repeat_n(0.0, count));
            } else {
                let samples = unsafe { std::slice::from_raw_parts(data as *const f32, count) };
                waiting.extend(samples.iter().copied());
            }
            unsafe { capture.ReleaseBuffer(frames)? };
        }
        if waiting.len() > MOST_WAITING {
            let extra = waiting.len() - FRAME * 2;
            waiting.drain(..extra);
        }
        // One packet every 20 ms of real time; silence when the PC played
        // nothing (loopback delivers nothing while nothing plays).
        let now = Instant::now();
        while now >= next {
            for sample in frame.iter_mut() {
                *sample = waiting.pop_front().unwrap_or(0.0);
            }
            let size = encoder.encode_float(&frame, &mut packet)?;
            let _ = packets.try_send(packet[..size].to_vec());
            next += Duration::from_millis(20);
            if now.duration_since(next) > Duration::from_millis(200) {
                next = now; // the thread was held up: don't burst to catch up
            }
        }
    }
    unsafe {
        let _ = client.Stop();
    }
    Ok(())
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Signals that activating a process-loopback client has finished.
#[implement(IActivateAudioInterfaceCompletionHandler, windows::Win32::System::Com::IAgileObject)]
struct Activated(std::sync::Mutex<Option<std_mpsc::Sender<()>>>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _operation: windows::core::Ref<'_, IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        if let Some(done) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = done.send(());
        }
        Ok(())
    }
}

impl windows::Win32::System::Com::IAgileObject_Impl for Activated_Impl {}

/// An audio client capturing one process tree.
fn process_client(pid: u32) -> Result<IAudioClient> {
    if pid == 0 {
        bail!("could not tell which program owns this window");
    }
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // A PROPVARIANT holding a BLOB (VT_BLOB = 65) that points at the parameters.
    #[repr(C)]
    struct BlobVariant {
        vt: u16,
        reserved: [u16; 3],
        size: u32,
        padding: u32,
        data: *mut u8,
    }
    let blob = BlobVariant {
        vt: 65,
        reserved: [0; 3],
        size: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
        padding: 0,
        data: &mut params as *mut _ as *mut u8,
    };
    const _: () = assert!(std::mem::size_of::<BlobVariant>() == std::mem::size_of::<PROPVARIANT>());
    let variant = unsafe { &*(&blob as *const BlobVariant as *const PROPVARIANT) };

    let (done, finished) = std_mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(std::sync::Mutex::new(Some(done))).into();
    let operation = unsafe {
        ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(variant), &handler)
            .context("this version of Windows can't capture one app's sound")?
    };
    finished.recv_timeout(Duration::from_secs(5)).map_err(|_| anyhow!("Windows did not open the app's sound in time"))?;
    let mut result = HRESULT(0);
    let mut unknown: Option<IUnknown> = None;
    unsafe { operation.GetActivateResult(&mut result, &mut unknown)? };
    result.ok().context("Windows would not open the app's sound")?;
    Ok(unknown.context("Windows opened no sound client")?.cast::<IAudioClient>()?)
}

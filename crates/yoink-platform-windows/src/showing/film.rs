//! Films of a window in H.264, made and played by the graphics card (ADR 0021).
//!
//! One picture goes in and one part comes out, with nothing in between: that is
//! what the encoders do in their mode for a constant quality. H.264 only knows
//! even sizes, so a picture may get one column or row more, and loses it again
//! on the other side.

use std::mem::ManuallyDrop;
use std::sync::OnceLock;
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_FAIL, LUID, RECT, VARIANT_TRUE};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VIDEO_ENCODER, D3D11_BOX,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL,
};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CODECAPI_AVEncCommonQuality, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaEventGenerator,
    IMFMediaType, IMFSample, IMFTransform, METransformHaveOutput, METransformNeedInput,
    MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_EVENT_FLAG_NO_WAIT, MF_EVENT_TYPE, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_LITE, MFStartup,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_REGISTER_TYPE_INFO, MFTEnum2, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_Quality, eAVEncH264VProfile_High,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoIncrementMTAUsage, CoTaskMemFree,
};
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
};
use windows::core::{Error, GUID, Interface, Result};
use yoink_media::FilmPart;

use super::card::Card;
use crate::input::touch;

/// Of 100. Scrolling text takes 5 KB a picture, a film 7 to 25 KB.
const QUALITY: u32 = 80;
/// What the encoders are told. They make as many pictures as they get.
const PICTURES: u32 = 60;
/// A bit rate has to be there, though it means nothing for this mode.
const BITS: u32 = 30_000_000;
/// Pictures between two that need nothing before them: only when asked for.
const GROUP: u32 = 36_000;
/// Pictures that the encoder may still look at.
const RING: usize = 3;
/// A graphics card that takes longer does not answer any more.
const PATIENCE: Duration = Duration::from_secs(1);
/// How often it is asked whether it is done.
const LOOK: Duration = Duration::from_micros(200);
/// Whoever watches a film does not touch the PC, and its screen may not turn off
/// meanwhile. This often is enough.
const STAY_ON: Duration = Duration::from_secs(20);
/// An encoder that nobody uses is let go after this time.
const UNUSED: Duration = Duration::from_secs(30);

/// Gets Windows' library for films going, once for all threads.
fn begin() -> Result<()> {
    static BEGUN: OnceLock<Result<()>> = OnceLock::new();
    let begun = BEGUN.get_or_init(|| {
        // SAFETY: neither is ever undone, so both hold for every thread.
        unsafe {
            CoIncrementMTAUsage()?;
            MFStartup(MF_VERSION, MFSTARTUP_LITE)
        }
    });
    begun.clone()
}

/// Whether this PC can play films. Takes a moment the first time.
pub fn can_play() -> bool {
    static ANSWER: OnceLock<bool> = OnceLock::new();
    *ANSWER.get_or_init(|| {
        let decoder = begin().and_then(|()| decoder());
        decoder
            .inspect_err(|error| tracing::info!(%error, "no films can be shown"))
            .is_ok()
    })
}

/// Windows' own, which leaves the work to the graphics card.
fn decoder() -> Result<IMFTransform> {
    // SAFETY: a plain call, once COM is there.
    unsafe { CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
}

fn even((width, height): (u32, u32)) -> (u32, u32) {
    (width.next_multiple_of(2), height.next_multiple_of(2))
}

fn number(value: u32) -> VARIANT {
    let value = VARIANT_0_0_0 { ulVal: value };
    variant(VT_UI4, value)
}

fn yes() -> VARIANT {
    let value = VARIANT_0_0_0 {
        boolVal: VARIANT_TRUE,
    };
    variant(VT_BOOL, value)
}

fn variant(vt: windows::Win32::System::Variant::VARENUM, value: VARIANT_0_0_0) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: value,
            }),
        },
    }
}

/// Lets the encoder or the decoder use `card`.
fn share(card: &Card, with: &IMFTransform) -> Result<IMFDXGIDeviceManager> {
    let (mut token, mut manager) = (0, None);
    // SAFETY: live variables. The manager is kept as long as `with`.
    unsafe {
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.ok_or_else(Error::empty)?;
        manager.ResetDevice(&card.device, token)?;
        with.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
        Ok(manager)
    }
}

/// Says what goes in or comes out.
fn kind(format: &GUID, (width, height): (u32, u32)) -> Result<IMFMediaType> {
    let pair = |a: u32, b: u32| u64::from(a) << 32 | u64::from(b);
    // SAFETY: plain values for a new object.
    unsafe {
        let kind = MFCreateMediaType()?;
        kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        kind.SetGUID(&MF_MT_SUBTYPE, format)?;
        kind.SetUINT64(&MF_MT_FRAME_SIZE, pair(width, height))?;
        kind.SetUINT64(&MF_MT_FRAME_RATE, pair(PICTURES, 1))?;
        kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(kind)
    }
}

/// Turns the colours of a picture into those of a film, or back.
struct Convert {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    kinds: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

impl Convert {
    /// For pictures of `size` in textures of `room`.
    fn new(card: &Card, size: (u32, u32), room: (u32, u32), to_film: bool) -> Result<Self> {
        let rate = DXGI_RATIONAL {
            Numerator: PICTURES,
            Denominator: 1,
        };
        let about = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: room.0,
            InputHeight: room.1,
            OutputFrameRate: rate,
            OutputWidth: size.0,
            OutputHeight: size.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let part = RECT {
            left: 0,
            top: 0,
            right: size.0 as i32,
            bottom: size.1 as i32,
        };
        let (picture, film) = (
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
        );
        let (from, to) = if to_film {
            (picture, film)
        } else {
            (film, picture)
        };
        // SAFETY: live objects of one device and complete descriptions.
        unsafe {
            let device: ID3D11VideoDevice = card.device.cast()?;
            let context: ID3D11VideoContext1 = card.context.cast()?;
            let kinds = device.CreateVideoProcessorEnumerator(&about)?;
            let processor = device.CreateVideoProcessor(&kinds, 0)?;
            context.VideoProcessorSetStreamColorSpace1(&processor, 0, from);
            context.VideoProcessorSetOutputColorSpace1(&processor, to);
            let progressive = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
            context.VideoProcessorSetStreamFrameFormat(&processor, 0, progressive);
            // Nothing is to be made more beautiful.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&part));
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&part));
            Ok(Self {
                device,
                context: context.cast()?,
                kinds,
                processor,
            })
        }
    }
}

impl Convert {
    /// `slice` is the one of `from` with the picture.
    fn run(&self, (from, slice): (&ID3D11Texture2D, u32), to: &ID3D11Texture2D) -> Result<()> {
        let input = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: slice,
                },
            },
        };
        let output = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let (mut seen, mut made) = (None, None);
        // SAFETY: textures of this device, and live variables. The view of the
        // input is let go by hand, as the description asks for that.
        unsafe {
            let (device, kinds) = (&self.device, &self.kinds);
            device.CreateVideoProcessorInputView(from, kinds, &input, Some(&mut seen))?;
            device.CreateVideoProcessorOutputView(to, kinds, &output, Some(&mut made))?;
            let made = made.ok_or_else(Error::empty)?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(seen),
                ..Default::default()
            };
            let streams = std::slice::from_ref(&stream);
            let done = (self.context).VideoProcessorBlt(&self.processor, &made, 0, streams);
            ManuallyDrop::drop(&mut stream.pInputSurface);
            done
        }
    }
}

/// Makes films of one size.
pub struct Maker {
    card: Card,
    size: (u32, u32),
    /// The picture, with an even size.
    picture: ID3D11Texture2D,
    convert: Convert,
    encoder: IMFTransform,
    events: IMFMediaEventGenerator,
    settings: ICodecAPI,
    /// What the encoder looks at, one after the other.
    ring: Vec<ID3D11Texture2D>,
    /// How many pictures there were.
    count: usize,
    /// How many more the encoder takes.
    wants: u32,
    _manager: IMFDXGIDeviceManager,
}

// SAFETY: it moves between threads as a whole and is used by one at a time. The
// library has no threads of its own for objects.
unsafe impl Send for Maker {}

impl Maker {
    /// Takes up to a quarter of a second.
    pub fn new(card: Card, size: (u32, u32)) -> Result<Self> {
        begin()?;
        let (room, target) = (even(size), D3D11_BIND_RENDER_TARGET.0 as u32);
        let film = |bind| {
            card.make(D3D11_TEXTURE2D_DESC {
                Width: room.0,
                Height: room.1,
                Format: DXGI_FORMAT_NV12,
                BindFlags: bind,
                ..Default::default()
            })
        };
        // Not every driver knows of the second purpose.
        let both = target | D3D11_BIND_VIDEO_ENCODER.0 as u32;
        let ring = (0..RING).map(|_| film(both).or_else(|_| film(target)));
        let ring = ring.collect::<Result<Vec<_>>>()?;
        let picture = card.make(D3D11_TEXTURE2D_DESC {
            Width: room.0,
            Height: room.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            BindFlags: target,
            ..Default::default()
        })?;
        let convert = Convert::new(&card, room, room, true)?;
        let encoder = encoder(&card)?;
        // SAFETY: plain calls in the order that the library asks for.
        unsafe {
            let about = encoder.GetAttributes()?;
            about.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let _ = about.SetUINT32(&MF_LOW_LATENCY, 1);
            let manager = share(&card, &encoder)?;
            let settings: ICodecAPI = encoder.cast()?;
            let quality = eAVEncCommonRateControlMode_Quality.0 as u32;
            settings.SetValue(&CODECAPI_AVEncCommonRateControlMode, &number(quality))?;
            settings.SetValue(&CODECAPI_AVEncCommonQuality, &number(QUALITY))?;
            settings.SetValue(&CODECAPI_AVLowLatencyMode, &yes())?;
            let _ = settings.SetValue(&CODECAPI_AVEncMPVGOPSize, &number(GROUP));
            let out = kind(&MFVideoFormat_H264, room)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, BITS)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            encoder.SetOutputType(0, &out, 0)?;
            encoder.SetInputType(0, &kind(&MFVideoFormat_NV12, room)?, 0)?;
            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                events: encoder.cast()?,
                card,
                size,
                picture,
                convert,
                encoder,
                settings,
                ring,
                count: 0,
                wants: 0,
                _manager: manager,
            })
        }
    }

    /// Looks at a picture on the graphics card, of the size it was made for.
    pub fn see(&self, from: &ID3D11Texture2D) {
        let ((width, height), room) = (self.size, even(self.size));
        // From one of its corners to the lower right one.
        let copy = |(left, top): (u32, u32), (x, y): (u32, u32)| {
            let part = D3D11_BOX {
                left,
                top,
                front: 0,
                right: width,
                bottom: height,
                back: 1,
            };
            let (to, context) = (&self.picture, &self.card.context);
            // SAFETY: textures of one device, and a part that lies in both.
            unsafe { context.CopySubresourceRegion(to, 0, x, y, 0, from, 0, Some(&part)) };
        };
        copy((0, 0), (0, 0));
        // What is too much looks like its neighbour.
        if room.0 > width {
            copy((width - 1, 0), (width, 0));
        }
        if room.1 > height {
            copy((0, height - 1), (0, height));
        }
    }

    /// Looks at a picture in memory, whose rows are `row` bytes apart.
    pub fn look_at(&self, bytes: &[u8], row: u32) -> Result<()> {
        let texture = self.card.texture(self.size, D3D11_USAGE_DEFAULT, 0, 0)?;
        let (width, height) = (self.size.0 as usize * 4, self.size.1 as usize);
        if row as usize * (height - 1) + width > bytes.len() {
            return Err(Error::empty());
        }
        // SAFETY: a texture of this size, and enough bytes for all of its rows.
        unsafe {
            let context = &self.card.context;
            context.UpdateSubresource(&texture, 0, None, bytes.as_ptr().cast(), row, 0);
        }
        self.see(&texture);
        Ok(())
    }

    /// The next part of the film: what it has looked at last. With `anew` it
    /// needs nothing before it.
    pub fn next(&mut self, anew: bool) -> Result<FilmPart> {
        let to = &self.ring[self.count % RING];
        self.convert.run((&self.picture, 0), to)?;
        let one = 10_000_000 / i64::from(PICTURES);
        // SAFETY: live objects, used in the order the library asks for. What it
        // gives back is let go once.
        let bytes = unsafe {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateDXGISurfaceBuffer(
                &ID3D11Texture2D::IID,
                to,
                0,
                false,
            )?)?;
            sample.SetSampleTime(self.count as i64 * one)?;
            sample.SetSampleDuration(one)?;
            if anew {
                let force = &CODECAPI_AVEncVideoForceKeyFrame;
                self.settings.SetValue(force, &number(1))?;
            }
            self.count += 1;
            while self.wants == 0 {
                self.wait_for(METransformNeedInput)?;
            }
            self.encoder.ProcessInput(0, &sample, 0)?;
            self.wants -= 1;
            self.wait_for(METransformHaveOutput)?;
            let sample = output(&self.encoder)?.ok_or_else(Error::empty)?;
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut at, mut len) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut at, None, Some(&mut len))?;
            let bytes = std::slice::from_raw_parts(at, len as usize).to_vec();
            buffer.Unlock()?;
            bytes
        };
        Ok(FilmPart {
            width: self.size.0,
            height: self.size.1,
            anew,
            bytes,
        })
    }

    /// Waits until the encoder says this. It says as well when it takes more.
    fn wait_for(&mut self, what: MF_EVENT_TYPE) -> Result<()> {
        let end = Instant::now() + PATIENCE;
        loop {
            // SAFETY: a live object.
            let said = unsafe {
                let event = self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT);
                event.and_then(|event| event.GetType())
            };
            match said {
                Ok(said) => {
                    if said == METransformNeedInput.0 as u32 {
                        self.wants += 1;
                    }
                    if said == what.0 as u32 {
                        return Ok(());
                    }
                }
                Err(error) if error.code() != MF_E_NO_EVENTS_AVAILABLE => return Err(error),
                Err(error) if Instant::now() > end => return Err(error),
                Err(_) => std::thread::sleep(LOOK),
            }
        }
    }
}

/// The encoder of a graphics card.
fn encoder(card: &Card) -> Result<IMFTransform> {
    let format = |format| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: format,
    };
    let (from, to) = (format(MFVideoFormat_NV12), format(MFVideoFormat_H264));
    let (mut about, mut all, mut count) = (None, std::ptr::null_mut(), 0);
    // SAFETY: live variables. The list and everything in it is let go once.
    unsafe {
        let LUID { LowPart, HighPart } = card.dxgi()?.GetAdapter()?.GetDesc()?.AdapterLuid;
        MFCreateAttributes(&mut about, 1)?;
        let about = about.ok_or_else(Error::empty)?;
        let luid = [LowPart.to_le_bytes(), HighPart.to_le_bytes()].concat();
        about.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid)?;
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&from),
            Some(&to),
            &about,
            &mut all,
            &mut count,
        )?;
        let found: Vec<Option<IMFActivate>> =
            (0..count as usize).map(|n| (*all.add(n)).take()).collect();
        CoTaskMemFree(Some(all.cast_const().cast()));
        let first = found.into_iter().flatten().next();
        first.ok_or_else(|| Error::from(E_FAIL))?.ActivateObject()
    }
}

/// What an encoder or a decoder has ready, in memory of its own.
fn output(of: &IMFTransform) -> Result<Option<IMFSample>> {
    let mut out = MFT_OUTPUT_DATA_BUFFER::default();
    let mut status = 0;
    // SAFETY: a live variable. What is in it afterwards is ours.
    unsafe {
        let done = of.ProcessOutput(0, std::slice::from_mut(&mut out), &mut status);
        ManuallyDrop::drop(&mut out.pEvents);
        let sample = ManuallyDrop::take(&mut out.pSample);
        done.map(|()| sample)
    }
}

/// Gets makers ready in the background, and lets go of one that nobody uses.
#[derive(Default)]
pub struct Films {
    maker: Option<Maker>,
    coming: Option<mpsc::Receiver<Result<Maker>>>,
    used: Option<Instant>,
    /// It did not work so often.
    failures: u32,
}

impl Films {
    /// Whether films of this size can be made now. If not, that begins with the
    /// question. Without a card the maker gets one of its own.
    pub fn ready(&mut self, card: Option<&Card>, size: (u32, u32)) -> bool {
        if let Some(coming) = &self.coming {
            match coming.try_recv() {
                Err(TryRecvError::Empty) => return false,
                Ok(Ok(maker)) => {
                    let (width, height) = maker.size;
                    tracing::info!(width, height, "a window can be shown as a film");
                    self.maker = Some(maker);
                }
                Ok(Err(error)) => self.failed(&error),
                Err(TryRecvError::Disconnected) => self.failed(&Error::from(E_FAIL)),
            }
            self.coming = None;
        }
        if self.maker.as_ref().is_some_and(|maker| maker.size == size) {
            self.used = Some(Instant::now());
            return true;
        }
        if self.failures < 2 {
            self.maker = None;
            let (tell, coming) = mpsc::channel();
            let card = card.cloned();
            let make = move || {
                let card = card.map_or_else(Card::get, Ok);
                let _ = tell.send(card.and_then(|card| Maker::new(card, size)));
            };
            let thread = std::thread::Builder::new().name("yoink-film".into());
            if thread.spawn(make).is_ok() {
                self.coming = Some(coming);
            }
        }
        false
    }

    /// Shows the maker the newest picture, of this size. `false` when it cannot
    /// take it.
    pub fn see(&mut self, size: (u32, u32), see: impl FnOnce(&Maker) -> Result<()>) -> bool {
        let maker = self.maker.as_ref().filter(|maker| maker.size == size);
        match maker.map(see) {
            Some(Ok(())) => return true,
            Some(Err(error)) => self.failed(&error),
            None => {}
        }
        self.maker = None;
        false
    }

    /// The next part of the film: what the maker has seen last. `None` when that
    /// does not work.
    pub fn next(&mut self, anew: bool) -> Option<FilmPart> {
        self.used = Some(Instant::now());
        match self.maker.as_mut()?.next(anew) {
            Ok(part) => return Some(part),
            Err(error) => self.failed(&error),
        }
        self.maker = None;
        None
    }

    /// No film is wanted at the moment.
    pub fn rest(&mut self) {
        if self.used.is_some_and(|used| used.elapsed() > UNUSED) {
            (self.maker, self.used) = (None, None);
        }
    }

    fn failed(&mut self, error: &Error) {
        self.failures += 1;
        tracing::info!(%error, failures = self.failures, "no film can be made");
    }
}

/// Plays films of one size.
pub struct Player {
    size: (u32, u32),
    decoder: IMFTransform,
    /// Known once there is a picture.
    convert: Option<Convert>,
    /// The picture, with an even size.
    picture: ID3D11Texture2D,
    count: i64,
    /// When the PC was told last that somebody is watching.
    touched: Option<Instant>,
    _manager: IMFDXGIDeviceManager,
}

// SAFETY: see `Maker`.
unsafe impl Send for Player {}

impl Player {
    pub fn new(card: &Card, size: (u32, u32)) -> Result<Self> {
        begin()?;
        let (decoder, room) = (decoder()?, even(size));
        let picture = card.make(D3D11_TEXTURE2D_DESC {
            Width: room.0,
            Height: room.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        })?;
        // SAFETY: plain calls in the order that the library asks for.
        let manager = unsafe {
            decoder
                .GetAttributes()?
                .SetUINT32(&CODECAPI_AVLowLatencyMode, 1)?;
            let manager = share(card, &decoder)?;
            decoder.SetInputType(0, &kind(&MFVideoFormat_H264, room)?, 0)?;
            choose(&decoder)?;
            decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            manager
        };
        Ok(Self {
            size,
            decoder,
            convert: None,
            picture,
            count: 0,
            touched: None,
            _manager: manager,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Takes in the next part, and gives the picture: with an even size, so the
    /// last column and row may be too much.
    pub fn next(&mut self, card: &Card, part: &[u8]) -> Result<&ID3D11Texture2D> {
        let len = u32::try_from(part.len()).map_err(|_| Error::from(E_FAIL))?;
        let one = 10_000_000 / i64::from(PICTURES);
        // SAFETY: the buffer has room for all of the part. The rest are plain
        // calls in the order that the library asks for.
        unsafe {
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut at = std::ptr::null_mut();
            buffer.Lock(&mut at, None, None)?;
            std::ptr::copy_nonoverlapping(part.as_ptr(), at, part.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.count * one)?;
            sample.SetSampleDuration(one)?;
            self.count += 1;
            self.decoder.ProcessInput(0, &sample, 0)?;
        }
        let mut shown = false;
        loop {
            match output(&self.decoder) {
                Ok(Some(sample)) => {
                    self.take(card, &sample)?;
                    shown = true;
                }
                Ok(None) => return Err(Error::empty()),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    choose(&self.decoder)?;
                    self.convert = None;
                }
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT && shown => {
                    if self.touched.is_none_or(|at| at.elapsed() > STAY_ON) {
                        self.touched = Some(Instant::now());
                        touch();
                    }
                    return Ok(&self.picture);
                }
                // Also when it keeps the picture back.
                Err(error) => return Err(error),
            }
        }
    }

    fn take(&mut self, card: &Card, sample: &IMFSample) -> Result<()> {
        let mut raw: Option<ID3D11Texture2D> = None;
        // SAFETY: live variables; the texture is of the card it was given.
        let (raw, slice, about) = unsafe {
            let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
            buffer.GetResource(&ID3D11Texture2D::IID, (&raw mut raw).cast())?;
            let raw = raw.ok_or_else(Error::empty)?;
            let mut about = D3D11_TEXTURE2D_DESC::default();
            raw.GetDesc(&mut about);
            (raw, buffer.GetSubresourceIndex()?, about)
        };
        let (size, room) = (even(self.size), (about.Width, about.Height));
        // A film can say any size of itself, whatever came with it.
        if room.0 < size.0 || room.1 < size.1 {
            return Err(Error::from(E_FAIL));
        }
        let convert = match self.convert.take() {
            Some(convert) => convert,
            None => Convert::new(card, size, room, false)?,
        };
        let convert = self.convert.insert(convert);
        convert.run((&raw, slice), &self.picture)
    }
}

/// Lets the decoder give pictures in the format that the graphics card takes.
fn choose(decoder: &IMFTransform) -> Result<()> {
    // SAFETY: plain queries. The list ends with an error.
    unsafe {
        for n in 0.. {
            let kind = decoder.GetOutputAvailableType(0, n)?;
            if kind.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                return decoder.SetOutputType(0, &kind, 0);
            }
        }
    }
    Err(Error::from(E_FAIL))
}

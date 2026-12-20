use crate::{
    Error, Pixels, Stats,
    native::{Apartment, Display},
    render::{Renderer, TextLayouts},
};
use island_core::{
    Stage, TextMeasurer,
    geometry::{Point, Viewport},
};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Imaging::*,
        System::{
            Com::*,
            Threading::{GetCurrentProcess, GetProcessTimes},
        },
        UI::WindowsAndMessaging::*,
    },
    core::HSTRING,
};

pub(crate) const OUTSIDE_DOWN: u32 = WM_APP + 6;
pub(crate) const REDUCED_MOTION: u32 = WM_APP + 7;
pub(crate) const WORK_WIDTH: u32 = WM_APP + 8;

/// Optional observer of the UI message pump. Diagnostics share the real input and GPU paths.
pub trait DesktopProbe {
    fn observe(&mut self, sample: Sample<'_>) -> Result<bool, Error>;
    fn deadline(&self) -> Option<Duration>;
}
pub struct Sample<'a> {
    pub(crate) stage: &'a Stage<TextLayouts>,
    pub(crate) renderer: Option<&'a Renderer>,
    pub(crate) display: Display,
    pub(crate) input: HWND,
    pub stats: &'a Stats,
    pub now: Duration,
}
impl Sample<'_> {
    pub fn stage(&self) -> &Stage<impl TextMeasurer> {
        self.stage
    }
    pub fn scale(&self) -> f32 {
        self.display.scale
    }
    pub fn viewport(&self) -> Viewport {
        self.display.viewport()
    }
    pub fn capture(&self) -> Result<Pixels, Error> {
        Ok(self
            .renderer
            .ok_or(Error::Check("no visible render target"))?
            .capture(self.display.extent())?)
    }
    pub fn presents(&self) -> u64 {
        self.renderer.map_or(0, |r| r.presents)
    }
    fn post(&self, msg: u32, p: Point, key: usize) -> Result<(), Error> {
        let screen = self.display.screen(p);
        let (x, y) = if msg == WM_MOUSEWHEEL {
            (screen.x, screen.y)
        } else {
            let mut window = RECT::default();
            // SAFETY: The probe targets this UI thread's live input HWND.
            unsafe { GetWindowRect(self.input, &mut window)? };
            (screen.x - window.left, screen.y - window.top)
        };
        let packed = (u32::from(y as u16) << 16) | u32::from(x as u16);
        // SAFETY: Messages carry only scalar coordinates; they target our hidden
        // input HWND through the same message pump as real mouse input.
        unsafe {
            PostMessageW(Some(self.input), msg, WPARAM(key), LPARAM(packed as isize))?;
        }
        Ok(())
    }
    pub fn click(&self, p: Point) -> Result<(), Error> {
        self.post(WM_LBUTTONDOWN, p, 1)?;
        self.post(WM_LBUTTONUP, p, 0)
    }
    pub fn move_pointer(&self, p: Point, pressed: bool) -> Result<(), Error> {
        self.post(WM_MOUSEMOVE, p, usize::from(pressed))
    }
    pub fn press(&self, p: Point) -> Result<(), Error> {
        self.post(WM_LBUTTONDOWN, p, 1)
    }
    pub fn right_press(&self, p: Point) -> Result<(), Error> {
        self.post(WM_RBUTTONDOWN, p, 2)
    }
    pub fn right_release(&self, p: Point) -> Result<(), Error> {
        self.post(WM_RBUTTONUP, p, 0)
    }
    /// Exercise narrow work areas on the same monitor and renderer.
    pub fn work_width(&self, width: Option<u16>) -> Result<(), Error> {
        self.post(
            WORK_WIDTH,
            Point::default(),
            usize::from(width.unwrap_or(0)),
        )
    }
    pub fn release(&self, p: Point) -> Result<(), Error> {
        self.post(WM_LBUTTONUP, p, 0)
    }
    pub fn capture_lost(&self) -> Result<(), Error> {
        self.post(WM_CAPTURECHANGED, Point::default(), 0)
    }
    pub fn outside(&self) -> Result<(), Error> {
        self.post(OUTSIDE_DOWN, Point::default(), 0)
    }
    pub fn wheel_at(&self, p: Point, delta: i16) -> Result<(), Error> {
        self.post(WM_MOUSEWHEEL, p, usize::from(delta as u16) << 16)
    }
    pub fn reduced_motion(&self, reduced: bool) -> Result<(), Error> {
        self.post(REDUCED_MOTION, Point::default(), usize::from(reduced))
    }
}

pub fn export_frames(directory: PathBuf, frames: Vec<(&'static str, Pixels)>) -> Result<(), Error> {
    std::thread::Builder::new()
        .name("Island PNG export".into())
        .spawn(move || -> Result<(), Error> {
            let _apartment = Apartment::init()?;
            std::fs::create_dir_all(&directory)?;
            for (name, pixels) in frames {
                write_png(&directory.join(format!("{name}.png")), pixels)?;
            }
            Ok(())
        })?
        .join()
        .map_err(|_| Error::Check("PNG export thread panicked"))?
}

pub fn process_cpu() -> Result<Duration, Error> {
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    // SAFETY: The process pseudo-handle is always valid and all four out-pointers are writable.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )?;
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Ok(Duration::from_nanos((ticks(kernel) + ticks(user)) * 100))
}

pub(crate) fn write_png(path: &Path, mut pixels: Pixels) -> Result<(), Error> {
    crate::render::unpremultiply(&mut pixels.bgra);
    // SAFETY: COM is initialized on this thread; WIC owns the stream. The BGRA buffer
    // covers every row at the specified stride and remains live until WritePixels returns.
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = wic.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(path.as_os_str()), GENERIC_WRITE.0)?;
        let encoder = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.ok_or(Error::Check("WIC returned no PNG frame"))?;
        frame.Initialize(None)?;
        frame.SetSize(pixels.width, pixels.height)?;
        let mut format = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut format)?;
        if format != GUID_WICPixelFormat32bppBGRA {
            return Err(Error::Check("WIC rejected straight BGRA"));
        }
        frame.WritePixels(pixels.height, pixels.width * 4, &pixels.bgra)?;
        frame.Commit()?;
        encoder.Commit()?;
    }
    Ok(())
}

//! A `CompositionDrawingSurface` updated with `BeginDraw(rect)`: the compositor keeps the pixels
//! outside the rectangle, so the CPU buffer is uploaded only where it changed.
//!
//! It serves `CoreWindow` (UWP), and the transparent Win32 windows through a `DesktopWindowTarget`.
//! The D3D11 device is a hardware one when there is a GPU, WARP otherwise.

use raw_window_handle::{Win32WindowHandle, WinRtWindowHandle};
use windows::{
    Foundation::Size,
    Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat},
    System::{DispatcherQueue, DispatcherQueueController},
    UI::Composition::{CompositionDrawingSurface, CompositionStretch, Compositor, SpriteVisual},
    Win32::{
        Foundation::{HMODULE, HWND, POINT, RECT, SIZE},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP},
            Direct3D11::{
                D3D11_BOX, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
                ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
            },
            Dxgi::{DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET},
        },
        System::WinRT::{
            Composition::{
                ICompositionDrawingSurfaceInterop, ICompositorDesktopInterop, ICompositorInterop,
            },
            CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        },
    },
    core::Interface as _,
};
use windows_numerics::Vector2;

use crate::{Acquired, Alpha, Backend, Contents, Error, Format, Rect, Region, Result};

fn win_err(call: &'static str) -> impl FnOnce(windows::core::Error) -> Error {
    move |e| match e.code() {
        // The GPU was reset, or its driver updated.
        DXGI_ERROR_DEVICE_HUNG | DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET => Error::Lost,
        _ => Error::platform(call, e),
    }
}

pub(crate) struct CompositionBackend {
    pixels: Vec<u32>,
    width: u32,
    /// The pixels are new, zero-filled, and not handed out yet.
    fresh: bool,
    _surface: CompositionDrawingSurface,
    interop: ICompositionDrawingSurfaceInterop,
    context: ID3D11DeviceContext,
    _visual: SpriteVisual,
    /// The `DesktopWindowTarget` or `CompositionTarget` showing the visual.
    _target: windows::core::IInspectable,
    _dispatcher: Option<DispatcherQueueController>,
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let create = |driver: D3D_DRIVER_TYPE| {
        let mut device = None;
        let mut context = None;
        // SAFETY: the out pointers are valid for the call.
        unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map(|()| (device.expect("created"), context.expect("created")))
    };
    create(D3D_DRIVER_TYPE_HARDWARE)
        .or_else(|_| create(D3D_DRIVER_TYPE_WARP))
        .map_err(win_err("D3D11CreateDevice"))
}

impl CompositionBackend {
    pub fn for_hwnd(window: Win32WindowHandle) -> Result<Self> {
        // A Win32 thread needs a dispatcher queue to host a compositor.
        let dispatcher = if DispatcherQueue::GetForCurrentThread().is_err() {
            let options = DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            };
            // SAFETY: plain options struct.
            Some(
                unsafe { CreateDispatcherQueueController(options) }
                    .map_err(win_err("CreateDispatcherQueueController"))?,
            )
        } else {
            None
        };
        let compositor = Compositor::new().map_err(win_err("Compositor"))?;
        let desktop: ICompositorDesktopInterop = compositor
            .cast()
            .map_err(win_err("ICompositorDesktopInterop"))?;
        // On top of the redirection surface of the window, which would hide the visual unless the
        // window has the `WS_EX_NOREDIRECTIONBITMAP` style, that winit doesn't set for transparency.
        // SAFETY: the window outlives the surface.
        let target =
            unsafe { desktop.CreateDesktopWindowTarget(HWND(window.hwnd.get() as _), true) }
                .map_err(win_err("CreateDesktopWindowTarget"))?;
        let visual = Self::create_visual(&compositor)?;
        target.SetRoot(&visual).map_err(win_err("SetRoot"))?;
        Self::new(
            &compositor,
            visual,
            target.cast().map_err(win_err("IInspectable"))?,
            dispatcher,
            Alpha::Premultiplied,
            // The target measures in pixels: a surface that doesn't have the size of the window, while
            // it's resized, is not scaled but shown from the top left corner.
            CompositionStretch::None,
        )
    }

    pub fn for_core_window(_window: WinRtWindowHandle, alpha: Alpha) -> Result<Self> {
        // The view of the calling thread, which owns the `CoreWindow`.
        let compositor = Compositor::new().map_err(win_err("Compositor"))?;
        let target = compositor
            .CreateTargetForCurrentView()
            .map_err(win_err("CreateTargetForCurrentView"))?;
        let visual = Self::create_visual(&compositor)?;
        target.SetRoot(&visual).map_err(win_err("SetRoot"))?;
        Self::new(
            &compositor,
            visual,
            target.cast().map_err(win_err("IInspectable"))?,
            None,
            alpha,
            // The view measures in DIPs: one surface pixel per window pixel, whatever the scale.
            CompositionStretch::Fill,
        )
    }

    /// A visual covering the window, whatever its DPI.
    fn create_visual(compositor: &Compositor) -> Result<SpriteVisual> {
        let visual = compositor
            .CreateSpriteVisual()
            .map_err(win_err("CreateSpriteVisual"))?;
        visual
            .SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })
            .map_err(win_err("SetRelativeSizeAdjustment"))?;
        Ok(visual)
    }

    fn new(
        compositor: &Compositor,
        visual: SpriteVisual,
        target: windows::core::IInspectable,
        dispatcher: Option<DispatcherQueueController>,
        alpha: Alpha,
        stretch: CompositionStretch,
    ) -> Result<Self> {
        let (device, context) = create_device()?;
        let interop: ICompositorInterop =
            compositor.cast().map_err(win_err("ICompositorInterop"))?;
        // SAFETY: a live D3D11 device.
        let graphics = unsafe { interop.CreateGraphicsDevice(&device) }
            .map_err(win_err("CreateGraphicsDevice"))?;
        let alpha = match alpha {
            Alpha::Opaque => DirectXAlphaMode::Ignore,
            Alpha::Premultiplied => DirectXAlphaMode::Premultiplied,
        };
        let surface = graphics
            .CreateDrawingSurface(
                Size {
                    Width: 1.0,
                    Height: 1.0,
                },
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                alpha,
            )
            .map_err(win_err("CreateDrawingSurface"))?;
        let brush = compositor
            .CreateSurfaceBrushWithSurface(&surface)
            .map_err(win_err("CreateSurfaceBrushWithSurface"))?;
        brush.SetStretch(stretch).map_err(win_err("SetStretch"))?;
        // Centered by default.
        brush
            .SetHorizontalAlignmentRatio(0.0)
            .map_err(win_err("SetHorizontalAlignmentRatio"))?;
        brush
            .SetVerticalAlignmentRatio(0.0)
            .map_err(win_err("SetVerticalAlignmentRatio"))?;
        visual.SetBrush(&brush).map_err(win_err("SetBrush"))?;
        Ok(Self {
            pixels: Vec::new(),
            width: 0,
            fresh: false,
            interop: surface
                .cast()
                .map_err(win_err("ICompositionDrawingSurfaceInterop"))?,
            _surface: surface,
            context,
            _visual: visual,
            _target: target,
            _dispatcher: dispatcher,
        })
    }

    /// Copy a rectangle of the pixels to the surface.
    fn upload(&self, rect: Rect) -> Result<()> {
        let update = RECT {
            left: rect.x as i32,
            top: rect.y as i32,
            right: rect.right() as i32,
            bottom: rect.bottom() as i32,
        };
        let mut offset = POINT::default();
        // SAFETY: `update` is inside the surface, `offset` receives where it lands in the texture.
        let texture: ID3D11Texture2D =
            unsafe { self.interop.BeginDraw(Some(&update), &mut offset) }
                .map_err(win_err("ICompositionDrawingSurfaceInterop::BeginDraw"))?;
        let dst = D3D11_BOX {
            left: offset.x as u32,
            top: offset.y as u32,
            front: 0,
            right: offset.x as u32 + rect.width,
            bottom: offset.y as u32 + rect.height,
            back: 1,
        };
        let src = &self.pixels[(rect.y * self.width + rect.x) as usize..];
        // SAFETY: `src` holds `rect.height` rows of `self.width` pixels from the corner.
        unsafe {
            self.context.UpdateSubresource(
                &texture,
                0,
                Some(&dst),
                src.as_ptr().cast(),
                self.width * 4,
                0,
            );
            self.interop.EndDraw()
        }
        .map_err(win_err("ICompositionDrawingSurfaceInterop::EndDraw"))?;
        Ok(())
    }
}

impl Backend for CompositionBackend {
    fn format(&self) -> Format {
        Format::Bgra8
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        // SAFETY: no draw is in progress.
        unsafe {
            self.interop.Resize(SIZE {
                cx: width as i32,
                cy: height as i32,
            })
        }
        .map_err(win_err("ICompositionDrawingSurfaceInterop::Resize"))?;
        self.pixels = vec![0; width as usize * height as usize];
        self.width = width;
        self.fresh = true;
        Ok(())
    }

    fn acquire(&mut self) -> Result<Option<Acquired>> {
        Ok(Some(Acquired {
            index: 0,
            ptr: self.pixels.as_mut_ptr(),
            stride: self.width,
            contents: if core::mem::take(&mut self.fresh) {
                Contents::Zeroed
            } else {
                Contents::History
            },
        }))
    }

    fn present(&mut self, _index: u8, damage: Region) -> Result<()> {
        for rect in damage {
            self.upload(rect)?;
        }
        Ok(())
    }
}

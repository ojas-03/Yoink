//! Direct-WinRT capability probe.
//!
//! windows-capture configures these settings internally; to answer S2's
//! questions precisely we also create a bare `GraphicsCaptureSession` here and
//! call each property setter individually so we can record exactly which call
//! fails on which OS build.

use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind,
    GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
use windows::core::Interface;

/// Creates a default D3D11 device + immediate context for the probe and for
/// presenting.
pub fn create_d3d11() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    // SAFETY: all out-params are valid; passing a null adapter requests the
    // default adapter. BGRA support is required for WGC swapchains.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    Ok((
        device.ok_or_else(windows::core::Error::from_thread)?,
        context.ok_or_else(windows::core::Error::from_thread)?,
    ))
}

fn window_size(hwnd: HWND) -> SizeInt32 {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid out-pointer.
    unsafe {
        let _ = GetWindowRect(hwnd, &mut rect);
    }
    SizeInt32 {
        Width: (rect.right - rect.left).max(1),
        Height: (rect.bottom - rect.top).max(1),
    }
}

fn report(name: &str, r: windows::core::Result<()>) {
    match r {
        Ok(()) => println!("  {name:<34} -> OK"),
        Err(e) => println!("  {name:<34} -> FAILED: {e}"),
    }
}

/// Creates a bare `GraphicsCaptureSession` for `hwnd` and pokes every property
/// S2 cares about, printing a support matrix.
pub fn probe_session(hwnd: HWND) -> windows::core::Result<()> {
    println!("--- WGC support probe for hwnd 0x{:x} ---", hwnd.0 as usize);

    let supported = GraphicsCaptureSession::IsSupported().unwrap_or(false);
    println!("  GraphicsCaptureSession::IsSupported      -> {supported}");

    for kind in [
        GraphicsCaptureAccessKind::Borderless,
        GraphicsCaptureAccessKind::Programmatic,
    ] {
        match GraphicsCaptureAccess::RequestAccessAsync(kind) {
            Ok(op) => match op.join() {
                Ok(status) => println!("  RequestAccess({kind:?})                -> {status:?}"),
                Err(e) => {
                    println!("  RequestAccess({kind:?})                -> join() failed: {e}")
                }
            },
            Err(e) => println!("  RequestAccess({kind:?})                -> request failed: {e}"),
        }
    }

    let (device, _context) = create_d3d11()?;
    let dxgi: IDXGIDevice = device.cast()?;
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? };
    let rt_device: IDirect3DDevice = inspectable.cast()?;

    // `factory` + `CreateForWindow` is the documented way to turn an
    // HWND into a GraphicsCaptureItem (same path windows-capture uses).
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    // SAFETY: `hwnd` is a real top-level window provided by the caller.
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd)? };

    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &rt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        1,
        window_size(hwnd),
    )?;
    let session = pool.CreateCaptureSession(&item)?;

    println!("--- property setters (pre-StartCapture) ---");
    report(
        "SetIsBorderRequired(false)",
        session.SetIsBorderRequired(false),
    );
    report(
        "SetIsCursorCaptureEnabled(false)",
        session.SetIsCursorCaptureEnabled(false),
    );
    report(
        "SetIncludeSecondaryWindows(true)",
        session.SetIncludeSecondaryWindows(true),
    );

    println!("--- getters after set ---");
    println!(
        "  IsBorderRequired                       -> {:?}",
        session.IsBorderRequired()
    );
    println!(
        "  IsCursorCaptureEnabled                 -> {:?}",
        session.IsCursorCaptureEnabled()
    );
    println!(
        "  IncludeSecondaryWindows                -> {:?}",
        session.IncludeSecondaryWindows()
    );

    session.Close()?;
    pool.Close()?;
    println!("--- probe done ---");
    Ok(())
}

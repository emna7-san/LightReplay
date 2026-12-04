//! One-shot screenshot: grab a single desktop frame via DXGI (GPU) and write a lossless PNG with WIC.
//! Nothing stays resident: a short-lived thread, no standing cost.
use crate::capture;
use crate::config::Config;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

fn timestamp() -> String {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let t = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

/// Returns (width, height, stride, BGRA pixels).
unsafe fn grab_dxgi(cfg: &Config) -> Result<(u32, u32, u32, Vec<u8>)> {
    let (device, ctx, dup) = capture::open_output(cfg)?;
    for _ in 0..12 {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        match dup.dup.AcquireNextFrame(100, &mut info, &mut res) {
            Ok(()) => {
                let src: ID3D11Texture2D = res.unwrap().cast()?;
                let mut d = D3D11_TEXTURE2D_DESC::default();
                src.GetDesc(&mut d);
                d.Usage = D3D11_USAGE_STAGING; d.BindFlags = 0; d.MiscFlags = 0;
                d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32; d.MipLevels = 1; d.ArraySize = 1;
                let mut st: Option<ID3D11Texture2D> = None;
                device.CreateTexture2D(&d, None, Some(&mut st))?;
                let st = st.unwrap();
                ctx.CopyResource(&st, &src);
                let _ = dup.dup.ReleaseFrame();
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
                let mut buf = vec![0u8; (m.RowPitch * d.Height) as usize];
                std::ptr::copy_nonoverlapping(m.pData as *const u8, buf.as_mut_ptr(), buf.len());
                ctx.Unmap(&st, 0);
                return Ok((d.Width, d.Height, m.RowPitch, buf));
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
            Err(e) => return Err(e),
        }
    }
    Err(Error::new(E_FAIL, "no frame"))
}

/// Fallback for a completely static desktop where DXGI delivers nothing.
unsafe fn grab_gdi() -> Result<(u32, u32, u32, Vec<u8>)> {
    let (w, h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
    let screen = GetDC(None);
    let mem = CreateCompatibleDC(Some(screen));
    let bmp = CreateCompatibleBitmap(screen, w, h);
    let old = SelectObject(mem, bmp.into());
    BitBlt(mem, 0, 0, w, h, Some(screen), 0, 0, SRCCOPY)?;
    let mut bi = BITMAPINFO::default();
    bi.bmiHeader = BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, biCompression: 0, ..Default::default() };
    let mut buf = vec![0u8; (w * h * 4) as usize];
    GetDIBits(mem, bmp, 0, h as u32, Some(buf.as_mut_ptr() as *mut _), &mut bi, DIB_RGB_COLORS);
    SelectObject(mem, old);
    let _ = DeleteObject(bmp.into()); let _ = DeleteDC(mem); ReleaseDC(None, screen);
    Ok((w as u32, h as u32, (w * 4) as u32, buf))
}

pub fn capture(cfg: &Config) -> Result<String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let (w, h, stride, buf) = match grab_dxgi(cfg) { Ok(v) => v, Err(_) => grab_gdi()? };
        let dir = cfg.shots_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("Screenshot_{}.png", timestamp()));
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let bmp = factory.CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppBGR, stride, &buf)?;
        let stream = factory.CreateStream()?;
        let wp: Vec<u16> = path.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
        stream.InitializeFromFilename(PCWSTR(wp.as_ptr()), GENERIC_WRITE.0)?;
        let enc = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame: Option<IWICBitmapFrameEncode> = None;
        enc.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.unwrap();
        frame.Initialize(None)?;
        frame.SetSize(w, h)?;
        let mut fmt = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut fmt)?;
        frame.WriteSource(&bmp, std::ptr::null())?;
        frame.Commit()?;
        enc.Commit()?;
        Ok(path.to_string_lossy().into_owned())
    }
}

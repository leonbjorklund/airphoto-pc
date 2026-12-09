use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use std::{ptr, slice, thread};

use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::Foundation::{E_FAIL, GlobalFree, HANDLE, HWND, SIZE};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HBITMAP, ReleaseDC,
};
use windows::Win32::Storage::EnhancedStorage::PKEY_Photo_DateTaken;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP, CLIPBOARD_FORMAT};
use windows::Win32::System::Recovery::{RESTART_NO_REBOOT, RegisterApplicationRestart};
use windows::Win32::UI::Shell::{
    DROPFILES, FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_WANTNUKEWARNING,
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem, IShellItem2,
    IShellItemImageFactory, SHCreateItemFromParsingName, SHFILEOPSTRUCTW, SHFileOperationW,
    SIGDN_FILESYSPATH, SIIGBF_THUMBNAILONLY, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, IDYES, MB_ICONQUESTION, MB_ICONWARNING, MB_OK,
    MB_YESNO, MESSAGEBOX_RESULT, MESSAGEBOX_STYLE, MessageBoxW, SW_SHOWNORMAL, WINDOW_EX_STYLE,
    WINDOW_STYLE,
};
use windows::core::{Error, HSTRING, PCWSTR, Result, h, w};

const CLIPBOARD_MAX_SIDE: i32 = 2560;

pub fn shell_image_bmp(path: &Path) -> Option<Vec<u8>> {
    let dib = on_sta(|| shell_image_dib(path, 512)).ok()?;
    let mut bmp = Vec::with_capacity(14 + dib.len());
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&(14 + dib.len() as u32).to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&(14 + size_of::<BITMAPINFOHEADER>() as u32).to_le_bytes());
    bmp.extend_from_slice(&dib);
    Some(bmp)
}

/// Pictures also provide bitmap data for apps that cannot paste files.
pub fn set_clipboard(path: &Path) -> io::Result<()> {
    Ok(on_sta(|| {
        let dib = crate::sync::is_picture_path(path)
            .then(|| shell_image_dib(path, CLIPBOARD_MAX_SIDE).ok())
            .flatten();
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                None,
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }?;
        let filled = fill_clipboard(window, path, dib.as_deref());
        let _ = unsafe { DestroyWindow(window) };
        filled
    })?)
}

/// Windows asks before permanently deleting files the Recycle Bin cannot hold.
pub fn recycle(paths: &[PathBuf]) {
    on_sta(|| {
        // SHFileOperationW requires a double-NUL-terminated path list.
        let mut from: Vec<u16> = paths
            .iter()
            .flat_map(|path| path.as_os_str().encode_wide().chain([0]))
            .collect();
        from.push(0);
        let mut operation = SHFILEOPSTRUCTW {
            wFunc: FO_DELETE,
            pFrom: PCWSTR(from.as_ptr()),
            fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING).0 as u16,
            ..Default::default()
        };
        unsafe { SHFileOperationW(&mut operation) };
    })
}

pub fn toast(
    aumid: &str,
    title: &str,
    small: &str,
    image: Option<&Path>,
    on_click: impl Fn() + Send + 'static,
) -> Result<()> {
    // Keep the latest notification alive for its click handler.
    static SHOWN: Mutex<Option<ToastNotification>> = Mutex::new(None);
    let content = XmlDocument::new()?;
    content.LoadXml(h!(
        r#"<toast><visual><binding template="ToastGeneric"><text/><text placement="attribution"/></binding></visual></toast>"#
    ))?;
    let texts = content.GetElementsByTagName(h!("text"))?;
    for (i, text) in (0..).zip([title, small]) {
        texts
            .Item(i)?
            .AppendChild(&content.CreateTextNode(&HSTRING::from(text))?)?;
    }
    if let Some(image) = image {
        let element = content.CreateElement(h!("image"))?;
        element.SetAttribute(h!("placement"), h!("appLogoOverride"))?;
        let src = format!("file:///{}", image.display());
        element.SetAttribute(h!("src"), &HSTRING::from(src))?;
        content
            .GetElementsByTagName(h!("binding"))?
            .Item(0)?
            .AppendChild(&element)?;
    }
    let toast = ToastNotification::CreateToastNotification(&content)?;
    toast.Activated(&TypedEventHandler::new(move |_, _| {
        on_click();
        Ok(())
    }))?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(aumid))?.Show(&toast)?;
    *SHOWN.lock().unwrap() = Some(toast);
    Ok(())
}

pub fn open(path: &Path) {
    on_sta(|| {
        let file = HSTRING::from(path.as_os_str());
        unsafe { ShellExecuteW(None, PCWSTR::null(), &file, None, None, SW_SHOWNORMAL) };
    })
}

/// The date taken that File Explorer shows, in nanoseconds since the Unix epoch.
pub fn date_taken(path: &Path) -> Option<i64> {
    on_sta(|| unsafe {
        let item: IShellItem2 =
            SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).ok()?;
        let time = item.GetFileTime(&PKEY_Photo_DateTaken).ok()?;
        // FILETIME counts 100-nanosecond intervals since 1601.
        let ticks = (i64::from(time.dwHighDateTime) << 32) | i64::from(time.dwLowDateTime);
        ticks.checked_sub(116_444_736_000_000_000)?.checked_mul(100)
    })
}

/// Blocks until the dialog closes. Call off the main thread.
pub fn pick_folder(owner: HWND, start: &Path) -> Option<PathBuf> {
    let owner = owner.0 as usize;
    on_sta(|| unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        dialog
            .SetOptions(dialog.GetOptions().ok()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .ok()?;
        let folder = start.ancestors().find_map(|folder| {
            SHCreateItemFromParsingName::<_, _, IShellItem>(
                &HSTRING::from(folder.as_os_str()),
                None,
            )
            .ok()
        });
        if let Some(folder) = folder {
            let _ = dialog.SetFolder(&folder);
        }
        dialog.Show(Some(HWND(owner as _))).ok()?;
        let name = dialog
            .GetResult()
            .ok()?
            .GetDisplayName(SIGDN_FILESYSPATH)
            .ok()?;
        let picked = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0 as _));
        Some(picked)
    })
}

pub fn ask_yes_no(owner: HWND, text: &str) -> bool {
    message(owner, text, MB_YESNO | MB_ICONQUESTION) == IDYES
}

pub fn tell(owner: HWND, text: &str) {
    message(owner, text, MB_OK | MB_ICONWARNING);
}

fn message(owner: HWND, text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    unsafe { MessageBoxW(Some(owner), &HSTRING::from(text), w!("AirPhoto PC"), style) }
}

pub fn register_restart() {
    let _ = unsafe { RegisterApplicationRestart(w!("--background"), RESTART_NO_REBOOT) };
}

pub(crate) fn on_sta<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    thread::scope(|scope| {
        scope
            .spawn(|| {
                let com = unsafe {
                    CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
                };
                let result = work();
                if com.is_ok() {
                    unsafe { CoUninitialize() };
                }
                result
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// Returns an opaque, 32-bit bottom-up DIB with its header.
fn shell_image_dib(path: &Path, max_side: i32) -> Result<Vec<u8>> {
    let factory: IShellItemImageFactory =
        unsafe { SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None) }?;
    let bitmap = unsafe {
        factory.GetImage(
            SIZE {
                cx: max_side,
                cy: max_side,
            },
            SIIGBF_THUMBNAILONLY,
        )
    }?;
    let dib = bitmap_dib(bitmap);
    let _ = unsafe { DeleteObject(bitmap.into()) };
    dib
}

fn bitmap_dib(bitmap: HBITMAP) -> Result<Vec<u8>> {
    let mut size = BITMAP::default();
    let read = unsafe {
        GetObjectW(
            bitmap.into(),
            size_of::<BITMAP>() as i32,
            Some((&raw mut size).cast()),
        )
    };
    if read == 0 {
        return Err(E_FAIL.into());
    }
    let header_len = size_of::<BITMAPINFOHEADER>();
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: header_len as u32,
            biWidth: size.bmWidth,
            biHeight: size.bmHeight,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut dib = vec![0; header_len + 4 * size.bmWidth as usize * size.bmHeight as usize];
    let pixels = dib[header_len..].as_mut_ptr().cast();
    let lines = unsafe {
        let screen = GetDC(None);
        let lines = GetDIBits(
            screen,
            bitmap,
            0,
            size.bmHeight as u32,
            Some(pixels),
            &mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, screen);
        lines
    };
    if lines != size.bmHeight {
        return Err(E_FAIL.into());
    }
    dib[..header_len].copy_from_slice(bytes_of(&info.bmiHeader));
    for pixel in dib[header_len..].as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
    Ok(dib)
}

fn fill_clipboard(window: HWND, path: &Path, dib: Option<&[u8]>) -> Result<()> {
    let mut opened = unsafe { OpenClipboard(Some(window)) };
    for _ in 1..10 {
        if opened.is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
        opened = unsafe { OpenClipboard(Some(window)) };
    }
    opened?;
    let filled = unsafe { EmptyClipboard() }
        .and_then(|()| set_clipboard_data(CF_HDROP, &drop_files(path)))
        .and_then(|()| dib.map_or(Ok(()), |dib| set_clipboard_data(CF_DIB, dib)));
    let closed = unsafe { CloseClipboard() };
    filled.and(closed)
}

fn set_clipboard_data(format: CLIPBOARD_FORMAT, bytes: &[u8]) -> Result<()> {
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let target = GlobalLock(memory);
        if target.is_null() {
            let error = Error::from_thread();
            let _ = GlobalFree(Some(memory));
            return Err(error);
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), target.cast(), bytes.len());
        let _ = GlobalUnlock(memory);
        if let Err(error) = SetClipboardData(format.0.into(), Some(HANDLE(memory.0))) {
            let _ = GlobalFree(Some(memory));
            return Err(error);
        }
    }
    Ok(())
}

fn drop_files(path: &Path) -> Vec<u8> {
    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        fWide: true.into(),
        ..Default::default()
    };
    let mut bytes = bytes_of(&header).to_vec();
    for unit in path.as_os_str().encode_wide().chain([0, 0]) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn bytes_of<T>(value: &T) -> &[u8] {
    unsafe { slice::from_raw_parts((value as *const T).cast(), size_of::<T>()) }
}

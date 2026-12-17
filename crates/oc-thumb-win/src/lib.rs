#[cfg(windows)]
mod win_thumb {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use windows::core::{implement, w, GUID, HRESULT, Interface, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, CLASS_E_CLASSNOTAVAILABLE, ERROR_IO_PENDING, ERROR_PIPE_BUSY, E_FAIL, E_POINTER,
        GENERIC_READ, GENERIC_WRITE, HANDLE, HINSTANCE, S_FALSE, S_OK, WAIT_OBJECT_0,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::Win32::Graphics::Gdi::{
        CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC,
    };
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICBitmapSource,
        IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom,
        WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING,
    };
    use windows::Win32::System::Pipes::WaitNamedPipeW;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IClassFactory, IClassFactory_Impl,
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        IInitializeWithItem, IInitializeWithItem_Impl, IShellItem, IThumbnailProvider,
        IThumbnailProvider_Impl, SIGDN_FILESYSPATH, WTSAT_ARGB, WTS_ALPHATYPE,
    };

    const THUMB_PIPE_NAME: PCWSTR = w!(r"\\.\pipe\OpenCloudRS_Thumb");

    /// Fixed CLSID `{8F4E2D1C-9B7A-4E6D-A5C3-2F1E8D7C6B5A}` for OpenCloud RS ThumbnailProvider.
    const CLSID_OC_THUMB_PROVIDER: GUID =
        GUID::from_u128(0x8f4e2d1c_9b7a_4e6d_a5c3_2f1e8d7c6b5a);

    static LIVE_OBJECTS: AtomicUsize = AtomicUsize::new(0);
    /// `IClassFactory::LockServer` count, apart from the live objects.
    static SERVER_LOCKS: AtomicUsize = AtomicUsize::new(0);

    #[implement(IInitializeWithItem, IThumbnailProvider)]
    struct OcThumbProvider {
        path: Mutex<Option<String>>,
    }

    impl OcThumbProvider {
        fn new() -> Self {
            LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
            Self {
                path: Mutex::new(None),
            }
        }
    }

    impl Drop for OcThumbProvider {
        fn drop(&mut self) {
            LIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
        }
    }

    impl IInitializeWithItem_Impl for OcThumbProvider_Impl {
        fn Initialize(
            &self,
            psi: Option<&IShellItem>,
            _grfmode: u32,
        ) -> windows::core::Result<()> {
            let item = psi.ok_or(windows::core::Error::from(E_POINTER))?;
            // SAFETY: `GetDisplayName` allocates a CoTaskMem string that we free right after reading.
            let pwstr: PWSTR = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH)? };
            let path_str = unsafe { pwstr.to_string() }.map_err(|_| E_FAIL);
            unsafe {
                CoTaskMemFree(Some(pwstr.0 as *const c_void));
            }
            let path_str = path_str?;
            *self.path.lock().map_err(|_| E_FAIL)? = Some(path_str);
            Ok(())
        }
    }

    impl IThumbnailProvider_Impl for OcThumbProvider_Impl {
        fn GetThumbnail(
            &self,
            cx: u32,
            phbmp: *mut HBITMAP,
            pdwalpha: *mut WTS_ALPHATYPE,
        ) -> windows::core::Result<()> {
            if phbmp.is_null() || pdwalpha.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe {
                *phbmp = HBITMAP::default();
                *pdwalpha = WTS_ALPHATYPE(0);
            }

            let path = self
                .path
                .lock()
                .map_err(|_| E_FAIL)?
                .clone()
                .ok_or(E_FAIL)?;

            let img_bytes = fetch_thumbnail_via_pipe(&path, cx).ok_or(E_FAIL)?;
            let hbmp = decode_image_to_hbitmap(&img_bytes).ok_or(E_FAIL)?;

            unsafe {
                *phbmp = hbmp;
                *pdwalpha = WTSAT_ARGB;
            }
            Ok(())
        }
    }

    fn fetch_thumbnail_via_pipe(local_path: &str, cx: u32) -> Option<Vec<u8>> {
        // SAFETY: opens the existing named pipe; fails at once if the daemon is not running.
        let open = || unsafe {
            CreateFileW(
                THUMB_PIPE_NAME,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                // Overlapped: every read/write below is bounded in time, so that a daemon that
                // stops answering can never freeze the Explorer's thumbnail host.
                FILE_FLAG_OVERLAPPED,
                None,
            )
        };
        let pipe: HANDLE = match open() {
            Ok(h) => h,
            // Every instance busy (several thumbnails asked at once): wait briefly for one.
            Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                // SAFETY: valid pipe name; bounded wait.
                if !unsafe { WaitNamedPipeW(THUMB_PIPE_NAME, 2000) }.as_bool() {
                    return None;
                }
                open().ok()?
            }
            Err(_) => return None,
        };

        struct HandleGuard(HANDLE);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        let _guard = HandleGuard(pipe);

        let path_bytes = local_path.as_bytes();
        let mut req = Vec::with_capacity(8 + path_bytes.len());
        req.extend_from_slice(&cx.to_le_bytes());
        req.extend_from_slice(&(path_bytes.len() as u32).to_le_bytes());
        req.extend_from_slice(path_bytes);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        write_exact(pipe, &req, deadline)?;

        let mut hdr = [0u8; 8];
        read_exact(pipe, &mut hdr, deadline)?;
        let status = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let data_len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        if status != 0 || data_len == 0 || data_len > 4 * 1024 * 1024 {
            return None;
        }

        let mut buf = vec![0u8; data_len];
        read_exact(pipe, &mut buf, deadline)?;
        Some(buf)
    }

    /// One overlapped read or write, waited for until `deadline` at most (then cancelled).
    fn pipe_io(pipe: HANDLE, deadline: std::time::Instant, op: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>) -> Option<u32> {
        // SAFETY: manual-reset event owned by this function; closed by the guard.
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.ok()?;
        struct EventGuard(HANDLE);
        impl Drop for EventGuard {
            fn drop(&mut self) {
                // SAFETY: event created above.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        let _event = EventGuard(event);
        let mut ov = OVERLAPPED { hEvent: event, ..Default::default() };
        match op(&mut ov) {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                let left = deadline.saturating_duration_since(std::time::Instant::now()).as_millis() as u32;
                // SAFETY: `ov` and the buffer outlive the I/O: on timeout it is cancelled and
                // waited for before returning.
                if unsafe { WaitForSingleObject(event, left) } != WAIT_OBJECT_0 {
                    unsafe {
                        let _ = CancelIoEx(pipe, Some(&ov));
                        let mut n = 0u32;
                        let _ = GetOverlappedResult(pipe, &ov, &mut n, true);
                    }
                    return None;
                }
            }
            Err(_) => return None,
        }
        let mut n = 0u32;
        // SAFETY: the operation completed; reads its result.
        unsafe { GetOverlappedResult(pipe, &ov, &mut n, false) }.ok()?;
        Some(n)
    }

    fn write_exact(pipe: HANDLE, mut data: &[u8], deadline: std::time::Instant) -> Option<()> {
        while !data.is_empty() {
            // SAFETY: `data` stays alive until `pipe_io` returns (it waits for completion).
            let written = pipe_io(pipe, deadline, |ov| unsafe { WriteFile(pipe, Some(data), None, Some(ov)) })?;
            if written == 0 {
                return None;
            }
            data = &data[written as usize..];
        }
        Some(())
    }

    fn read_exact(pipe: HANDLE, mut out: &mut [u8], deadline: std::time::Instant) -> Option<()> {
        while !out.is_empty() {
            let read = {
                let buf: &mut [u8] = out;
                // SAFETY: `buf` stays alive until `pipe_io` returns (it waits for completion).
                pipe_io(pipe, deadline, |ov| unsafe { ReadFile(pipe, Some(buf), None, Some(ov)) })?
            };
            if read == 0 {
                return None;
            }
            out = &mut out[read as usize..];
        }
        Some(())
    }

    /// Balances a successful `CoInitializeEx` on this (host-owned) thread.
    struct ComScope(bool);
    impl Drop for ComScope {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: paired with the successful `CoInitializeEx` of this scope.
                unsafe { CoUninitialize() };
            }
        }
    }

    fn decode_image_to_hbitmap(bytes: &[u8]) -> Option<HBITMAP> {
        // SAFETY: COM/WIC/GDI calls on valid objects; the COM scope is declared first so that
        // every COM object below is released before `CoUninitialize`.
        unsafe {
            // S_OK / S_FALSE must be balanced; RPC_E_CHANGED_MODE (host apartment) must not.
            let _com = ComScope(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
            let stream = factory.CreateStream().ok()?;
            stream.InitializeFromMemory(bytes).ok()?;
            let decoder = factory
                .CreateDecoderFromStream(
                    &stream,
                    std::ptr::null(),
                    WICDecodeMetadataCacheOnDemand,
                )
                .ok()?;
            let frame = decoder.GetFrame(0).ok()?;
            let src: IWICBitmapSource = frame.cast().ok()?;
            let bgra = WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGRA, &src).ok()?;

            let mut width = 0u32;
            let mut height = 0u32;
            bgra.GetSize(&mut width, &mut height).ok()?;
            if width == 0 || height == 0 || width > 4096 || height > 4096 {
                return None;
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32), // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits: *mut c_void = std::ptr::null_mut();
            let hbmp = CreateDIBSection(HDC::default(), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .ok()?;
            if bits.is_null() {
                let _ = DeleteObject(hbmp);
                return None;
            }

            let stride = width * 4;
            let buf_size = stride * height;
            let dst = std::slice::from_raw_parts_mut(bits as *mut u8, buf_size as usize);
            if bgra.CopyPixels(std::ptr::null(), stride, dst).is_err() {
                // Not handed to Explorer: ours to free.
                let _ = DeleteObject(hbmp);
                return None;
            }
            let _ = (WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom);
            Some(hbmp)
        }
    }

    #[implement(IClassFactory)]
    struct OcThumbClassFactory;

    impl OcThumbClassFactory {
        fn new() -> Self {
            LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
            Self
        }
    }

    impl Drop for OcThumbClassFactory {
        fn drop(&mut self) {
            LIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
        }
    }

    impl IClassFactory_Impl for OcThumbClassFactory_Impl {
        fn CreateInstance(
            &self,
            punkouter: Option<&windows::core::IUnknown>,
            riid: *const GUID,
            ppvobject: *mut *mut c_void,
        ) -> windows::core::Result<()> {
            if riid.is_null() || ppvobject.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: checked non-null; the out-parameter is cleared before any failure.
            unsafe { *ppvobject = std::ptr::null_mut() };
            if punkouter.is_some() {
                return Err(windows::core::Error::from(HRESULT(-2147221232))); // CLASS_E_NOAGGREGATION
            }
            let provider: IThumbnailProvider = OcThumbProvider::new().into();
            unsafe { provider.query(&*riid, ppvobject).ok() }
        }

        fn LockServer(&self, flock: windows::Win32::Foundation::BOOL) -> windows::core::Result<()> {
            if flock.as_bool() {
                SERVER_LOCKS.fetch_add(1, Ordering::AcqRel);
            } else {
                // An unbalanced unlock must not wrap the counter around.
                let _ = SERVER_LOCKS.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
            }
            Ok(())
        }
    }

    #[no_mangle]
    pub unsafe extern "system" fn DllGetClassObject(
        rclsid: *const GUID,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        if rclsid.is_null() || riid.is_null() || ppv.is_null() {
            return E_POINTER;
        }
        *ppv = std::ptr::null_mut();
        if *rclsid != CLSID_OC_THUMB_PROVIDER {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory: IClassFactory = OcThumbClassFactory::new().into();
        factory.query(&*riid, ppv)
    }

    #[no_mangle]
    pub unsafe extern "system" fn DllCanUnloadNow() -> HRESULT {
        if LIVE_OBJECTS.load(Ordering::Acquire) == 0 && SERVER_LOCKS.load(Ordering::Acquire) == 0 {
            S_OK
        } else {
            S_FALSE
        }
    }

    #[no_mangle]
    pub unsafe extern "system" fn DllMain(
        _hinst: HINSTANCE,
        _reason: u32,
        _reserved: *mut c_void,
    ) -> i32 {
        1
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE};

        /// A daemon that accepts the connection but never answers must not block the
        /// thumbnail host: the read gives up at the deadline.
        #[test]
        fn silent_pipe_server_cannot_hang_the_reader() {
            let name = windows::core::HSTRING::from(format!(r"\\.\pipe\oc-thumb-test-{}", std::process::id()));
            // SAFETY: plain Win32 pipe creation/opening for the test; handles closed below.
            unsafe {
                let server = CreateNamedPipeW(
                    &name,
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE,
                    1,
                    4096,
                    4096,
                    0,
                    None,
                );
                assert!(!server.is_invalid());
                let client = CreateFileW(
                    &name,
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
                .unwrap();
                let t0 = std::time::Instant::now();
                let deadline = t0 + std::time::Duration::from_millis(300);
                assert!(write_exact(client, b"ping", deadline).is_some());
                let mut buf = [0u8; 8];
                assert!(read_exact(client, &mut buf, deadline).is_none());
                let took = t0.elapsed();
                assert!(took < std::time::Duration::from_secs(2), "reader blocked for {took:?}");
                let _ = CloseHandle(client);
                let _ = CloseHandle(server);
            }
        }
    }
}

#[cfg(windows)]
mod win_thumb {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use windows::core::{implement, w, GUID, HRESULT, Interface, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, CLASS_E_CLASSNOTAVAILABLE, E_FAIL, E_POINTER, GENERIC_READ, GENERIC_WRITE,
        HANDLE, HINSTANCE, S_FALSE, S_OK,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateDIBSection, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC,
    };
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICBitmapSource,
        IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom,
        WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, OPEN_EXISTING,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, IClassFactory, IClassFactory_Impl,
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

    #[implement(IInitializeWithItem, IThumbnailProvider)]
    struct OcThumbProvider {
        path: Mutex<Option<String>>,
    }

    impl OcThumbProvider {
        fn new() -> Self {
            LIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
            Self {
                path: Mutex::new(None),
            }
        }
    }

    impl Drop for OcThumbProvider {
        fn drop(&mut self) {
            LIVE_OBJECTS.fetch_sub(1, Ordering::Relaxed);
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
        // SAFETY: Opens existing named pipe; fails immediately if daemon is offline.
        let pipe: HANDLE = unsafe {
            CreateFileW(
                THUMB_PIPE_NAME,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
            .ok()?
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

        write_exact(pipe, &req)?;

        let mut hdr = [0u8; 8];
        read_exact(pipe, &mut hdr)?;
        let status = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let data_len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        if status != 0 || data_len == 0 || data_len > 4 * 1024 * 1024 {
            return None;
        }

        let mut buf = vec![0u8; data_len];
        read_exact(pipe, &mut buf)?;
        Some(buf)
    }

    fn write_exact(pipe: HANDLE, mut data: &[u8]) -> Option<()> {
        while !data.is_empty() {
            let mut written = 0u32;
            unsafe {
                WriteFile(pipe, Some(data), Some(&mut written), None).ok()?;
            }
            if written == 0 {
                return None;
            }
            data = &data[written as usize..];
        }
        Some(())
    }

    fn read_exact(pipe: HANDLE, mut out: &mut [u8]) -> Option<()> {
        while !out.is_empty() {
            let mut read = 0u32;
            unsafe {
                ReadFile(pipe, Some(out), Some(&mut read), None).ok()?;
            }
            if read == 0 {
                return None;
            }
            out = &mut out[read as usize..];
        }
        Some(())
    }

    fn decode_image_to_hbitmap(bytes: &[u8]) -> Option<HBITMAP> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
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
                return None;
            }

            let stride = width * 4;
            let buf_size = stride * height;
            let dst = std::slice::from_raw_parts_mut(bits as *mut u8, buf_size as usize);
            bgra.CopyPixels(std::ptr::null(), stride, dst).ok()?;
            let _ = (WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom);
            Some(hbmp)
        }
    }

    #[implement(IClassFactory)]
    struct OcThumbClassFactory;

    impl OcThumbClassFactory {
        fn new() -> Self {
            LIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
            Self
        }
    }

    impl Drop for OcThumbClassFactory {
        fn drop(&mut self) {
            LIVE_OBJECTS.fetch_sub(1, Ordering::Relaxed);
        }
    }

    impl IClassFactory_Impl for OcThumbClassFactory_Impl {
        fn CreateInstance(
            &self,
            punkouter: Option<&windows::core::IUnknown>,
            riid: *const GUID,
            ppvobject: *mut *mut c_void,
        ) -> windows::core::Result<()> {
            if punkouter.is_some() {
                return Err(windows::core::Error::from(HRESULT(-2147221232))); // CLASS_E_NOAGGREGATION
            }
            if riid.is_null() || ppvobject.is_null() {
                return Err(E_POINTER.into());
            }
            let provider: IThumbnailProvider = OcThumbProvider::new().into();
            unsafe { provider.query(&*riid, ppvobject).ok() }
        }

        fn LockServer(&self, flock: windows::Win32::Foundation::BOOL) -> windows::core::Result<()> {
            if flock.as_bool() {
                LIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
            } else {
                LIVE_OBJECTS.fetch_sub(1, Ordering::Relaxed);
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
        if LIVE_OBJECTS.load(Ordering::Relaxed) == 0 {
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
}

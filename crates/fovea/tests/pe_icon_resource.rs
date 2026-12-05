//! Integration tests verifying that `fovea.exe` embeds the multi-resolution "Focal Check"
//! Win32 PE icon resource (`RT_GROUP_ICON` #1 + 7 `RT_ICON` entries) and can be extracted by the
//! Windows Shell (`ExtractIconExW`).

#[cfg(windows)]
#[allow(unsafe_code)]
mod win32_pe_icon_tests {
    use std::ffi::c_void;
    use std::ptr::{null_mut, without_provenance};

    type Bool = i32;
    type Dword = u32;
    type Uint = u32;
    type Handle = *mut c_void;
    type Hmodule = Handle;
    type Hrsrc = Handle;
    type Hglobal = Handle;
    type Hicon = Handle;
    type Hbitmap = Handle;

    const LOAD_LIBRARY_AS_DATAFILE: Dword = 0x0000_0002;
    const RT_ICON: usize = 3;
    const RT_GROUP_ICON: usize = 14;
    const PRIMARY_ICON_GROUP_ID: usize = 1;

    #[repr(C)]
    struct IconInfo {
        f_icon: Bool,
        x_hotspot: Dword,
        y_hotspot: Dword,
        hbm_mask: Hbitmap,
        hbm_color: Hbitmap,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(lp_lib_file_name: *const u16, h_file: Handle, dw_flags: Dword)
        -> Hmodule;
        fn FreeLibrary(h_lib_module: Hmodule) -> Bool;
        fn FindResourceW(h_module: Hmodule, lp_name: *const u16, lp_type: *const u16) -> Hrsrc;
        fn SizeofResource(h_module: Hmodule, h_res_info: Hrsrc) -> Dword;
        fn LoadResource(h_module: Hmodule, h_res_info: Hrsrc) -> Hglobal;
        fn LockResource(h_res_data: Hglobal) -> *const u8;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ExtractIconExW(
            lpsz_file: *const u16,
            n_icon_index: i32,
            phicon_large: *mut Hicon,
            phicon_small: *mut Hicon,
            n_icons: Uint,
        ) -> Uint;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn DestroyIcon(h_icon: Hicon) -> Bool;
        fn GetIconInfo(h_icon: Hicon, piconinfo: *mut IconInfo) -> Bool;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn DeleteObject(ho: Handle) -> Bool;
    }

    fn wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn make_int_resource(id: usize) -> *const u16 {
        without_provenance(id)
    }

    #[test]
    fn fovea_exe_embeds_primary_rt_group_icon_and_extracts_valid_hicons() {
        let exe_path = env!("CARGO_BIN_EXE_fovea");
        let wide_exe = wide_null(exe_path);

        // 1. Inspect the PE resource directory directly via LoadLibraryExW(LOAD_LIBRARY_AS_DATAFILE).
        // SAFETY: `wide_exe` is NUL-terminated UTF-16 pointing to the built `fovea.exe` binary.
        let module =
            unsafe { LoadLibraryExW(wide_exe.as_ptr(), null_mut(), LOAD_LIBRARY_AS_DATAFILE) };
        assert!(
            !module.is_null(),
            "LoadLibraryExW(LOAD_LIBRARY_AS_DATAFILE) must open {exe_path}"
        );

        // SAFETY: `module` is a live datafile module handle until `FreeLibrary` below.
        unsafe {
            let group_res = FindResourceW(
                module,
                make_int_resource(PRIMARY_ICON_GROUP_ID),
                make_int_resource(RT_GROUP_ICON),
            );
            assert!(
                !group_res.is_null(),
                "fovea.exe must contain RT_GROUP_ICON #1"
            );

            let group_size = SizeofResource(module, group_res) as usize;
            let group_global = LoadResource(module, group_res);
            assert!(
                !group_global.is_null(),
                "LoadResource(RT_GROUP_ICON #1) must succeed"
            );
            let group_ptr = LockResource(group_global);
            assert!(
                !group_ptr.is_null(),
                "LockResource(RT_GROUP_ICON #1) must succeed"
            );

            let group_bytes = std::slice::from_raw_parts(group_ptr, group_size);
            let u16_at = |at: usize| u16::from_le_bytes([group_bytes[at], group_bytes[at + 1]]);
            let u32_at = |at: usize| {
                u32::from_le_bytes([
                    group_bytes[at],
                    group_bytes[at + 1],
                    group_bytes[at + 2],
                    group_bytes[at + 3],
                ])
            };

            let expected_dims: [u8; 7] = [16, 24, 32, 48, 64, 128, 0];
            assert_eq!(u16_at(0), 0, "GRPICONDIR idReserved");
            assert_eq!(u16_at(2), 1, "GRPICONDIR idType = ICO");
            assert_eq!(
                u16_at(4) as usize,
                expected_dims.len(),
                "GRPICONDIR idCount must contain all 7 icon sizes"
            );
            assert_eq!(group_size, 6 + expected_dims.len() * 14);

            for (idx, &expected_dim) in expected_dims.iter().enumerate() {
                let entry = 6 + idx * 14;
                assert_eq!(group_bytes[entry], expected_dim, "entry {idx} bWidth");
                assert_eq!(group_bytes[entry + 1], expected_dim, "entry {idx} bHeight");
                assert_eq!(u16_at(entry + 4), 1, "entry {idx} wPlanes");
                assert_eq!(u16_at(entry + 6), 32, "entry {idx} wBitCount");
                let bytes_in_res = u32_at(entry + 8);
                let icon_id = usize::from(u16_at(entry + 12));

                let icon_res = FindResourceW(
                    module,
                    make_int_resource(icon_id),
                    make_int_resource(RT_ICON),
                );
                assert!(
                    !icon_res.is_null(),
                    "RT_ICON #{icon_id} referenced by RT_GROUP_ICON must exist in PE resources"
                );
                assert_eq!(
                    SizeofResource(module, icon_res),
                    bytes_in_res,
                    "RT_ICON #{icon_id} resource size must match GRPICONDIRENTRY"
                );
            }

            let _ = FreeLibrary(module);
        }

        // 2. Verify Windows Shell extraction via `ExtractIconExW`.
        // SAFETY: `wide_exe` is NUL-terminated; passing index -1 queries icon group count.
        let icon_count =
            unsafe { ExtractIconExW(wide_exe.as_ptr(), -1, null_mut(), null_mut(), 0) };
        assert!(
            icon_count >= 1,
            "ExtractIconExW must report at least 1 embedded icon group in {exe_path}"
        );

        let mut large_icon: Hicon = null_mut();
        let mut small_icon: Hicon = null_mut();
        // SAFETY: `large_icon` and `small_icon` receive extracted HICONs destroyed below.
        let extracted =
            unsafe { ExtractIconExW(wide_exe.as_ptr(), 0, &mut large_icon, &mut small_icon, 1) };
        assert!(
            extracted >= 1,
            "ExtractIconExW must extract primary icon handles from {exe_path}"
        );
        assert!(
            !large_icon.is_null(),
            "extracted large HICON must be non-null"
        );
        assert!(
            !small_icon.is_null(),
            "extracted small HICON must be non-null"
        );

        for hicon in [large_icon, small_icon] {
            let mut info = IconInfo {
                f_icon: 0,
                x_hotspot: 0,
                y_hotspot: 0,
                hbm_mask: null_mut(),
                hbm_color: null_mut(),
            };
            // SAFETY: `hicon` is a valid extracted icon; returned GDI bitmaps and the icon itself
            // are freed immediately after inspection.
            unsafe {
                assert_ne!(GetIconInfo(hicon, &mut info), 0, "GetIconInfo must succeed");
                assert_eq!(info.f_icon, 1, "extracted handle must be an icon");
                assert!(!info.hbm_color.is_null());
                assert!(!info.hbm_mask.is_null());
                let _ = DeleteObject(info.hbm_color);
                let _ = DeleteObject(info.hbm_mask);
                assert_ne!(DestroyIcon(hicon), 0, "DestroyIcon must succeed");
            }
        }
    }
}

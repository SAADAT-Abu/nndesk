//! Windows module for unified safe loading of the system's built-in `d3dcompiler_47.dll` and HLSL
//! -> DXBC compilation.
//!
//! Design and security trade-offs:
//! - unifies the three duplicated `D3DCompile` dynamic loading paths of `capture/win_dxgi_hdr.rs`,
//!   `codec/win_d3d11_shader.rs` and `codec/win_d3d11_ayuv_shader.rs`,
//!   removing three parallel FFI declarations and their maintenance drift;
//! - forces `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` to load the built-in DLL only from
//!   the system directory,
//!   fixing at the root the risk of the old `LoadLibraryW` being hijacked through the current
//!   working directory;
//! - compiles uniformly with `D3DCOMPILE_OPTIMIZATION_LEVEL3` and hands the output `ID3DBlob`
//!   immediately to a RAII handle for release,
//!   while a process-wide `OnceLock` caches the symbol entry for zero repeated loading cost.
//!
//! @author kongweiguang

use std::{
    ffi::{CStr, c_char, c_void},
    ptr,
    sync::OnceLock,
};

use windows::{
    Win32::Graphics::Direct3D::ID3DBlob,
    core::{HRESULT, Interface},
};

/// Searches only System32 to load the system's built-in DLL, preventing working directory
/// hijacking.
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

/// Win32 `D3DCOMPILE_OPTIMIZATION_LEVEL3`: enables the highest level of instruction optimization
/// for full-screen pixel shaders.
const D3DCOMPILE_OPTIMIZATION_LEVEL3: u32 = 1 << 15;

/// Cached pair of compiled (vertex shader, pixel shader) DXBC bytecode.
pub(crate) type CompiledShaderPair = (Vec<u8>, Vec<u8>);

type FnD3DCompile = unsafe extern "system" fn(
    p_src_data: *const c_void,
    src_data_size: usize,
    p_source_name: *const c_char,
    p_defines: *const c_void,
    p_include: *const c_void,
    p_entrypoint: *const c_char,
    p_target: *const c_char,
    flags1: u32,
    flags2: u32,
    pp_code: *mut *mut c_void,
    pp_error_msgs: *mut *mut c_void,
) -> HRESULT;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(
        lp_lib_file_name: *const u16,
        h_file: *mut c_void,
        dw_flags: u32,
    ) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *const c_void;
}

/// Process-wide cache of the `D3DCompile` function entry of `d3dcompiler_47.dll`.
static D3D_COMPILE_FN: OnceLock<Result<FnD3DCompile, String>> = OnceLock::new();

/// Dynamically loads from System32 and caches process-wide the `D3DCompile` symbol exported by
/// `d3dcompiler_47.dll`.
fn load_d3d_compile() -> Result<FnD3DCompile, String> {
    let cached = D3D_COMPILE_FN.get_or_init(|| {
        let dll_name: Vec<u16> = "d3dcompiler_47.dll\0".encode_utf16().collect();
        // SAFETY: loads the system's built-in `d3dcompiler_47.dll` searching only System32; it
        // stays resident and needs no unloading.
        let module = unsafe {
            LoadLibraryExW(
                dll_name.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err("Cannot load d3dcompiler_47.dll from System32".to_owned());
        }
        // SAFETY: queries the standard exported function `D3DCompile`.
        let sym = unsafe { GetProcAddress(module, c"D3DCompile".as_ptr()) };
        if sym.is_null() {
            return Err("d3dcompiler_47.dll does not export D3DCompile".to_owned());
        }
        // SAFETY: the function signature strictly matches Win32 `D3DCompile`.
        Ok(unsafe { std::mem::transmute::<*const c_void, FnD3DCompile>(sym) })
    });
    cached.clone()
}

/// Calls `D3DCompile` to compile a single inline HLSL source into DXBC bytecode and releases the
/// underlying `ID3DBlob` immediately.
pub(crate) fn compile_hlsl(source: &str, entry: &CStr, target: &CStr) -> Result<Vec<u8>, String> {
    let compile = load_d3d_compile()?;
    let mut code_raw: *mut c_void = ptr::null_mut();
    let mut err_raw: *mut c_void = ptr::null_mut();
    // SAFETY: passes a valid source slice and NUL-terminated entry/target strings, and the returned
    // COM pointer is handed over to the RAII `ID3DBlob` immediately.
    let hr = unsafe {
        compile(
            source.as_ptr().cast(),
            source.len(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            entry.as_ptr(),
            target.as_ptr(),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code_raw,
            &mut err_raw,
        )
    };
    // SAFETY: every non-null pointer output by `D3DCompile` is a valid `ID3DBlob` COM object.
    let err_blob = (!err_raw.is_null()).then(|| unsafe { ID3DBlob::from_raw(err_raw) });
    // SAFETY: every non-null pointer output by `D3DCompile` is a valid `ID3DBlob` COM object.
    let code_blob = (!code_raw.is_null()).then(|| unsafe { ID3DBlob::from_raw(code_raw) });

    if hr.is_err() {
        let diag = err_blob
            .as_ref()
            .map(|blob| {
                // SAFETY: reads the contents of the `ID3DBlob` diagnostics buffer.
                unsafe {
                    let ptr = blob.GetBufferPointer().cast::<u8>();
                    let len = blob.GetBufferSize();
                    if ptr.is_null() || len == 0 {
                        String::new()
                    } else {
                        String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).into_owned()
                    }
                }
            })
            .unwrap_or_default();
        return Err(format!(
            "HLSL({entry:?}/{target:?}) compilation failed: {hr:?} {diag}"
        ));
    }

    let blob =
        code_blob.ok_or_else(|| "D3DCompile succeeded but returned no bytecode blob".to_owned())?;
    // SAFETY: reads the successfully compiled DXBC byte slice and copies it into an owned
    // `Vec<u8>`.
    unsafe {
        let ptr = blob.GetBufferPointer().cast::<u8>();
        let len = blob.GetBufferSize();
        if ptr.is_null() || len == 0 {
            return Err("D3DCompile returned an empty bytecode buffer".to_owned());
        }
        Ok(std::slice::from_raw_parts(ptr, len).to_vec())
    }
}

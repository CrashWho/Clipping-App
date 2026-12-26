//! Crash nativi (es. dentro FFmpeg): una riga nel log con codice
//! dell'eccezione, modulo e offset, così si capisce dove si è rotto.

use windows::Win32::Foundation::{EXCEPTION_STACK_OVERFLOW, HMODULE};
use windows::Win32::System::Diagnostics::Debug::{EXCEPTION_POINTERS, SetUnhandledExceptionFilter};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows::core::PCWSTR;

/// `EXCEPTION_CONTINUE_SEARCH`: dopo il log Windows chiude l'app come sempre.
const CONTINUE_SEARCH: i32 = 0;

pub fn install() {
    unsafe { SetUnhandledExceptionFilter(Some(filter)) };
}

unsafe extern "system" fn filter(info: *const EXCEPTION_POINTERS) -> i32 {
    let rec = unsafe { info.as_ref().and_then(|i| i.ExceptionRecord.as_ref()) };
    let Some(rec) = rec else {
        return CONTINUE_SEARCH;
    };
    let code = rec.ExceptionCode;
    let addr = rec.ExceptionAddress as usize;
    let thread = std::thread::current();
    let what = if code == EXCEPTION_STACK_OVERFLOW {
        " (stack overflow)"
    } else {
        ""
    };
    crate::log_msg(&format!(
        "crash: eccezione {:#010x}{what} a {} nel thread {}",
        code.0 as u32,
        module_of(addr),
        thread.name().unwrap_or("senza nome"),
    ));
    CONTINUE_SEARCH
}

/// `modulo.dll+0xoffset` dell'indirizzo, o l'indirizzo nudo.
fn module_of(addr: usize) -> String {
    let mut module = HMODULE::default();
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(addr as *const u16),
            &mut module,
        )
    };
    if found.is_err() {
        return format!("{addr:#x}");
    }
    let mut buf = [0u16; 260];
    let len = unsafe { GetModuleFileNameW(Some(module), &mut buf) } as usize;
    let path = String::from_utf16_lossy(&buf[..len]);
    let name = path.rsplit('\\').next().unwrap_or(&path).to_string();
    format!("{name}+{:#x}", addr - module.0 as usize)
}

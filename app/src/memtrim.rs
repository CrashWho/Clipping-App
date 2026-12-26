//! Memoria restituita a Windows quando la finestra torna in tray.

/// Working set e memoria privata del processo, in MB.
pub fn usage_mb() -> (f64, f64) {
    use windows::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut c).cast::<PROCESS_MEMORY_COUNTERS>(),
            c.cb,
        )
    };
    if !ok.as_bool() {
        return (0.0, 0.0);
    }
    let mb = |b: usize| b as f64 / (1024.0 * 1024.0);
    (mb(c.WorkingSetSize), mb(c.PrivateUsage))
}

/// Compatta l'heap del processo e svuota il working set: le pagine tornano
/// a Windows e il Task Manager mostra la memoria davvero in uso. Quelle che
/// servono di nuovo rientrano alla prossima apertura (un po' più lenta).
pub fn trim() {
    use windows::Win32::System::Memory::{
        GetProcessHeap, HEAP_FLAGS, HeapCompact, SETPROCESSWORKINGSETSIZEEX_FLAGS,
        SetProcessWorkingSetSizeEx,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;
    let (ws, private) = usage_mb();
    unsafe {
        if let Ok(heap) = GetProcessHeap() {
            HeapCompact(heap, HEAP_FLAGS(0));
        }
        let _ = SetProcessWorkingSetSizeEx(
            GetCurrentProcess(),
            usize::MAX,
            usize::MAX,
            SETPROCESSWORKINGSETSIZEEX_FLAGS(0),
        );
    }
    let (ws2, private2) = usage_mb();
    crate::log_msg(&format!(
        "memoria restituita in tray: working set {ws:.0} → {ws2:.0} MB, privata {private:.0} → {private2:.0} MB"
    ));
}

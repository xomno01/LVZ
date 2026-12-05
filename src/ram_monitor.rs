//! Lightweight Win32 process memory sampler using `K32GetProcessMemoryInfo`.

use windows_sys::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

#[derive(Debug, Clone, Copy, Default)]
pub struct RamStats {
    pub private_mb: f64,
    pub working_set_mb: f64,
}

pub fn sample_current_process_ram() -> RamStats {
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let ok = K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
            pmc.cb,
        );
        if ok == 0 {
            return RamStats::default();
        }
        const MIB: f64 = 1024.0 * 1024.0;
        RamStats {
            private_mb: pmc.PrivateUsage as f64 / MIB,
            working_set_mb: pmc.WorkingSetSize as f64 / MIB,
        }
    }
}

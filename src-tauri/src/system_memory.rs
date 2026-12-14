#[derive(Clone, Copy, Debug)]
pub struct SystemMemory {
    pub installed_mb: Option<u64>,
    pub total_mb: u64,
    pub available_mb: u64,
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct MemoryStatusEx {
    length: u32,
    memory_load: u32,
    total_physical: u64,
    available_physical: u64,
    total_page_file: u64,
    available_page_file: u64,
    total_virtual: u64,
    available_virtual: u64,
    available_extended_virtual: u64,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetPhysicallyInstalledSystemMemory(kilobytes: *mut u64) -> i32;
    fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
}

#[cfg(windows)]
pub fn read_system_memory() -> Option<SystemMemory> {
    let mut status = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        ..Default::default()
    };
    // SAFETY: the structure has the documented size and remains valid for the
    // duration of the call.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return None;
    }

    const MEBIBYTE: u64 = 1024 * 1024;
    let mut installed_kb = 0u64;
    // SAFETY: Windows receives a writable ULONGLONG for the duration of the call.
    let installed = unsafe { GetPhysicallyInstalledSystemMemory(&mut installed_kb) };
    Some(SystemMemory {
        installed_mb: (installed != 0 && installed_kb >= status.total_physical / 1024)
            .then_some(installed_kb / 1024),
        total_mb: status.total_physical / MEBIBYTE,
        available_mb: status.available_physical / MEBIBYTE,
    })
}

#[cfg(not(windows))]
pub fn read_system_memory() -> Option<SystemMemory> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn physical_memory_includes_available_and_hardware_reserved_memory() {
        let memory = super::read_system_memory().expect("Windows memory status");
        assert!(memory.total_mb > 0);
        assert!(memory.available_mb <= memory.total_mb);
        if let Some(installed) = memory.installed_mb {
            assert!(installed >= memory.total_mb);
        }
    }
}

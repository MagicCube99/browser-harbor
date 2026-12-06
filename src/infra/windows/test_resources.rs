//! Test-process counters only; no process enumeration or browser observation.
#[derive(Clone, Copy, Default)]
pub(crate) struct Snapshot {
    pub rss_bytes: u64,
    pub cpu_100ns: u64,
    pub read_bytes: u64,
    pub written_bytes: u64,
}

pub(crate) fn snapshot() -> std::io::Result<Snapshot> {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::{
            ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::{GetCurrentProcess, GetProcessIoCounters, GetProcessTimes, IO_COUNTERS},
        },
    };
    let mut memory = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    let mut io = IO_COUNTERS::default();
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the pseudo-handle refers only to this test process; every output points
    // to a live, correctly sized Win32 structure. No handle ownership is transferred.
    let success = unsafe {
        let process = GetCurrentProcess();
        GetProcessMemoryInfo(process, &mut memory, std::mem::size_of_val(&memory) as u32) != 0
            && GetProcessIoCounters(process, &mut io) != 0
            && GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) != 0
    };
    if !success {
        return Err(std::io::Error::last_os_error());
    }
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    Ok(Snapshot {
        rss_bytes: memory.WorkingSetSize as u64,
        cpu_100ns: ticks(kernel).saturating_add(ticks(user)),
        read_bytes: io.ReadTransferCount,
        written_bytes: io.WriteTransferCount,
    })
}

#[test]
fn counters_observe_current_process_memory_and_work() {
    let before = snapshot().unwrap();
    assert!(before.rss_bytes > 0, "current-process RSS must be observed");
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("counters.dat");
    std::fs::write(&path, vec![73; 1024 * 1024]).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.len(), 1024 * 1024);
    let after = snapshot().unwrap();
    assert!(after.cpu_100ns >= before.cpu_100ns);
    assert!(after.written_bytes > before.written_bytes);
    assert!(after.read_bytes > before.read_bytes);
}

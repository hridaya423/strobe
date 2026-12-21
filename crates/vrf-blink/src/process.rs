use std::fs;
use std::io::Write;
use std::path::Path;

const CACHE_PREFIX: &str = "vrf-blink-";

pub fn cache_name() -> String {
    format!("{CACHE_PREFIX}{}", std::process::id())
}

/// Removes the CEF cache directories of processes that died before they could, such as a
/// cancelled render.
pub fn remove_stale_caches(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid = name
            .to_str()
            .and_then(|name| name.strip_prefix(CACHE_PREFIX))
            .and_then(|pid| pid.parse::<u32>().ok());
        if pid.is_some_and(|pid| pid != std::process::id() && !owned(&entry.path(), pid)) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(unix)]
fn owned(_: &Path, pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// Whether the process that made `cache` still runs. Windows soon gives a dead process's id to
/// another program, which then started after the directory was made.
#[cfg(windows)]
fn owned(cache: &Path, pid: u32) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, FILETIME, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };
    let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
    let handle = match unsafe { OpenProcess(access, false, pid) } {
        Ok(handle) => handle,
        Err(error) => return error.code() == ERROR_ACCESS_DENIED.to_hresult(),
    };
    let running = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
    let mut started = FILETIME::default();
    let mut unused = [FILETIME::default(); 3];
    let [exit, kernel, user] = &mut unused;
    let timed = unsafe { GetProcessTimes(handle, &mut started, exit, kernel, user) }.is_ok();
    let _ = unsafe { CloseHandle(handle) };
    let started = u64::from(started.dwHighDateTime) << 32 | u64::from(started.dwLowDateTime);
    let reused = timed && fs::metadata(cache).is_ok_and(|made| made.creation_time() < started);
    running && !reused
}

/// Kills this process's CEF helpers, which are its children that run from the app bundle.
#[cfg(target_os = "macos")]
pub fn kill_helpers() {
    unsafe extern "C" {
        fn proc_listchildpids(
            parent: libc::pid_t,
            buffer: *mut libc::c_void,
            size: libc::c_int,
        ) -> libc::c_int;
    }
    let Some(frameworks) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.canonicalize().ok())
        .and_then(|exe| Some(exe.parent()?.parent()?.join("Frameworks")))
    else {
        return;
    };
    let mut children = [0 as libc::pid_t; 256];
    unsafe {
        proc_listchildpids(
            libc::getpid(),
            children.as_mut_ptr().cast(),
            size_of_val(&children) as libc::c_int,
        )
    };
    for pid in children.into_iter().filter(|pid| *pid > 0) {
        let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let length =
            unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
        let helper = length > 0
            && std::str::from_utf8(&path[..length as usize])
                .is_ok_and(|path| Path::new(path).starts_with(&frameworks));
        if helper {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

/// Kills this process's CEF helpers, which are its children that run this executable.
#[cfg(windows)]
pub fn kill_helpers() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    let Some(name) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.file_name()?.to_str().map(str::to_lowercase))
    else {
        return;
    };
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) };
    while more.is_ok() {
        let length = entry.szExeFile.iter().position(|unit| *unit == 0);
        let exe = String::from_utf16_lossy(&entry.szExeFile[..length.unwrap_or_default()]);
        if entry.th32ParentProcessID == std::process::id() && exe.to_lowercase() == name {
            let pid = entry.th32ProcessID;
            if let Ok(helper) = unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) } {
                let _ = unsafe { TerminateProcess(helper, 0) };
                let _ = unsafe { CloseHandle(helper) };
            }
        }
        more = unsafe { Process32NextW(snapshot, &mut entry) };
    }
    let _ = unsafe { CloseHandle(snapshot) };
}

/// Ends the process now, after the standard streams are flushed, running no destructors or
/// exit handlers: CEF's threads are still up.
pub fn leave(code: i32) -> ! {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    #[cfg(unix)]
    unsafe {
        libc::_exit(code)
    }
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        let _ = unsafe { TerminateProcess(GetCurrentProcess(), code as u32) };
        std::process::abort()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_cache_directories_of_dead_processes_are_removed() {
        let dir = std::env::temp_dir().join(format!("vrf-stale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut dead = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        dead.wait().unwrap();
        let stale = dir.join(format!("{CACHE_PREFIX}{}", dead.id()));
        let mut running = std::process::Command::new(if cfg!(windows) { "cmd" } else { "cat" })
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let kept = [
            cache_name(),
            format!("{CACHE_PREFIX}{}", running.id()),
            format!("{CACHE_PREFIX}tests"),
            "vrf-cache".to_owned(),
        ];
        for name in kept.iter() {
            fs::create_dir_all(dir.join(name)).unwrap();
        }
        fs::create_dir_all(stale.join("Default")).unwrap();
        remove_stale_caches(&dir);
        assert!(!stale.exists());
        for name in &kept {
            assert!(dir.join(name).exists(), "{name} was removed");
        }
        running.kill().unwrap();
        running.wait().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_program_that_got_the_id_of_a_dead_process_does_not_keep_its_cache() {
        let dir = std::env::temp_dir().join(format!("vrf-reused-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let old = dir.join("old");
        fs::create_dir_all(&old).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let mut later = std::process::Command::new("cmd")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let cache = dir.join(format!("{CACHE_PREFIX}{}", later.id()));
        fs::rename(&old, &cache).unwrap();
        remove_stale_caches(&dir);
        assert!(!cache.exists());
        later.kill().unwrap();
        later.wait().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}

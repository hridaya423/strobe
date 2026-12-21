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
        if pid.is_some_and(|pid| pid != std::process::id() && !alive(pid)) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

#[cfg(windows)]
fn alive(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(handle) => {
            let running = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
            let _ = unsafe { CloseHandle(handle) };
            running
        }
        Err(error) => error.code() == ERROR_ACCESS_DENIED.to_hresult(),
    }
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

/// Kills this process's CEF helpers, which are its children that run this executable, and waits
/// for them to let go of the cache directory.
#[cfg(windows)]
pub fn kill_helpers() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    };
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
    let mut helpers = Vec::new();
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) };
    while more.is_ok() {
        let length = entry.szExeFile.iter().position(|unit| *unit == 0);
        let exe = String::from_utf16_lossy(&entry.szExeFile[..length.unwrap_or_default()]);
        if entry.th32ParentProcessID == std::process::id() && exe.to_lowercase() == name {
            let access = PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
            if let Ok(helper) = unsafe { OpenProcess(access, false, entry.th32ProcessID) } {
                let _ = unsafe { TerminateProcess(helper, 0) };
                helpers.push(helper);
            }
        }
        more = unsafe { Process32NextW(snapshot, &mut entry) };
    }
    let _ = unsafe { CloseHandle(snapshot) };
    for helper in helpers {
        unsafe { WaitForSingleObject(helper, 2000) };
        let _ = unsafe { CloseHandle(helper) };
    }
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
}

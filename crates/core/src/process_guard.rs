//! 跨平台子进程树守护原语：
//! - Windows：基于 Job Object（`KILL_ON_JOB_CLOSE`），主进程退出或崩溃时由内核销毁全部子进程树；
//!   显式强杀时使用 `taskkill /F /T /PID`。
//! - Unix（macOS / Linux）：将子进程置于独立进程组（`process_group(0)`），强杀时对整个进程组发送 `SIGKILL`。

/// 托管进程组守卫：Windows 持有 Job Object 句柄，Unix 为轻量零开销占位类型。
pub struct ProcessGroupGuard {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for ProcessGroupGuard {}
#[cfg(windows)]
unsafe impl Sync for ProcessGroupGuard {}

#[cfg(windows)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

/// 创建进程树守护器（Windows 创建 `KILL_ON_JOB_CLOSE` Job Object；Unix 直接返回有效守卫）。
pub fn create_kill_on_close_guard() -> Option<ProcessGroupGuard> {
    #[cfg(windows)]
    {
        use std::mem::{size_of, zeroed};
        use std::ptr::null;
        use windows_sys::Win32::Foundation::GetLastError;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        unsafe {
            let handle = CreateJobObjectW(null(), null());
            if handle.is_null() {
                let err = GetLastError();
                tracing::warn!(win32_error = err, "创建 Windows Job Object 失败");
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                let err = GetLastError();
                tracing::warn!(win32_error = err, "配置 Windows Job Object 限额失败");
                windows_sys::Win32::Foundation::CloseHandle(handle);
                return None;
            }
            Some(ProcessGroupGuard { handle })
        }
    }
    #[cfg(not(windows))]
    {
        Some(ProcessGroupGuard {})
    }
}

/// 为即将启动的 `std::process::Command` 配置平台隔离选项（Windows 无窗口，Unix 独立进程组）。
pub fn configure_std_command(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
}

/// 将已启动的子进程 PID 纳入守护器（Windows 绑定到 Job Object；Unix 已通过 `process_group(0)` 隔离）。
pub fn assign_pid(guard: &ProcessGroupGuard, pid: u32) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };

        unsafe {
            let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if proc_handle.is_null() {
                let err = GetLastError();
                tracing::warn!(
                    pid,
                    win32_error = err,
                    "OpenProcess 失败，无法将子进程加入 Job Object"
                );
                return;
            }
            let ok = AssignProcessToJobObject(guard.handle, proc_handle);
            if ok == 0 {
                let err = GetLastError();
                tracing::warn!(pid, win32_error = err, "AssignProcessToJobObject 失败");
            }
            CloseHandle(proc_handle);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (guard, pid);
    }
}

/// 同步强杀整个进程树（可用于 `Drop` 兜底）。
pub fn kill_process_tree_sync(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        use std::process::Stdio;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("taskkill.exe")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(unix)]
    {
        if pid > 0 && pid <= i32::MAX as u32 {
            // 负 PID 表示向整个进程组发送 SIGKILL
            unsafe {
                let _ = libc::kill(-(pid as i32), libc::SIGKILL);
                let _ = libc::kill(pid as i32, libc::SIGKILL);
            }
        }
    }
}

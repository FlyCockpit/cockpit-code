//! Process ownership on Windows. A suspended child joins its job before any
//! user code runs, so descendants cannot escape between spawn and assignment.
use std::{
    io,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    ptr::null,
    sync::{Arc, Mutex, Weak},
};
use tokio::process::{Child, Command};
use windows_sys::Win32::{
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    },
    Storage::FileSystem::SYNCHRONIZE,
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        },
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, GetProcessIdOfThread, OpenProcess, OpenThread,
            ResumeThread, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
            WaitForSingleObject,
        },
    },
};

static JOBS: Mutex<Vec<Weak<OwnedHandle>>> = Mutex::new(Vec::new());

const CHILD_FLAGS: u32 = CREATE_SUSPENDED | CREATE_NO_WINDOW;

pub struct Job(Arc<OwnedHandle>);

impl Job {
    fn create() -> io::Result<Self> {
        // SAFETY: null attributes and name request a new non-inheritable job.
        let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the handle and correctly sized limits remain live throughout the call.
        if unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(Arc::new(job)))
    }

    pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, Self)> {
        let job = Self::create()?;
        let mut child = command
            .creation_flags(CHILD_FLAGS)
            .kill_on_drop(true)
            .spawn()?;
        let attach = child
            .raw_handle()
            .zip(child.id())
            .ok_or_else(|| io::Error::other("missing suspended child handle or ID"))
            .and_then(|(handle, pid)| job.attach(handle, pid));
        if let Err(error) = attach {
            let _ = child.start_kill();
            return Err(error);
        }
        Ok((child, job))
    }

    pub fn spawn_std(
        command: &mut std::process::Command,
    ) -> io::Result<(std::process::Child, Self)> {
        let job = Self::create()?;
        let mut child = command.creation_flags(CHILD_FLAGS).spawn()?;
        if let Err(error) = job.attach(child.as_raw_handle(), child.id()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok((child, job))
    }

    fn attach(&self, process: HANDLE, pid: u32) -> io::Result<()> {
        // SAFETY: these handles belong to the live job and suspended child.
        if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let thread = initial_thread(pid)?;
        // SAFETY: this is the initial thread of our job's suspended child.
        match unsafe { ResumeThread(thread.as_raw_handle()) } {
            1 => (),
            u32::MAX => return Err(io::Error::last_os_error()),
            _ => return Err(io::Error::other("unexpected child thread suspend count")),
        }
        let mut jobs = JOBS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        jobs.retain(|existing| existing.strong_count() > 0);
        jobs.push(Arc::downgrade(&self.0));
        Ok(())
    }

    pub fn terminate(&self) {
        terminate(&self.0);
    }
}

fn initial_thread(pid: u32) -> io::Result<OwnedHandle> {
    // SAFETY: these flags select the system-wide thread snapshot.
    let snapshot = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    // SAFETY: the snapshot and size-initialized entry are live.
    let mut present = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
    while present != 0 {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: open an independently owned handle and verify it still names the child.
            let handle = owned(unsafe {
                OpenThread(
                    THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                    0,
                    entry.th32ThreadID,
                )
            })?;
            if unsafe { GetProcessIdOfThread(handle.as_raw_handle()) } == pid {
                return Ok(handle);
            }
            return Err(io::Error::other("suspended child's thread changed"));
        }
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        // SAFETY: same live entry and snapshot as Thread32First.
        present = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
    }
    Err(io::Error::other(
        "could not find suspended child's initial thread",
    ))
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: all callers pass a newly returned, independently owned handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

fn terminate(job: &OwnedHandle) {
    // SAFETY: this live handle references a job created by this module.
    unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
}

pub(crate) fn kill_all() {
    let mut jobs = JOBS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    for job in jobs.drain(..).filter_map(|weak| weak.upgrade()) {
        terminate(&job);
    }
}

pub(crate) fn pid_alive(pid: u32) -> Option<bool> {
    if pid == 0 {
        return None;
    }
    // SAFETY: OpenProcess accepts a numeric ID and returns a new handle.
    let process = match owned(unsafe { OpenProcess(SYNCHRONIZE, 0, pid) }) {
        Ok(process) => process,
        Err(error) => {
            return match error.raw_os_error().map(|code| code as u32) {
                Some(ERROR_INVALID_PARAMETER) => Some(false),
                Some(ERROR_ACCESS_DENIED) => Some(true),
                _ => None,
            };
        }
    };
    // SAFETY: the process handle is live and has SYNCHRONIZE access.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } {
        WAIT_TIMEOUT => Some(true),
        WAIT_OBJECT_0 => Some(false),
        _ => None,
    }
}

pub(crate) fn host() -> String {
    let mut name = [0u16; 256];
    let mut len = name.len() as u32;
    // SAFETY: name and its in/out length remain live.
    if unsafe {
        windows_sys::Win32::System::WindowsProgramming::GetComputerNameW(
            name.as_mut_ptr(),
            &mut len,
        )
    } != 0
    {
        String::from_utf16_lossy(&name[..len as usize])
    } else {
        "unknown-host".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Stdio, time::Duration};
    use tokio::io::{AsyncBufReadExt, BufReader};
    use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;

    const FIXTURE: &str = "COCKPIT_CODE_WINDOWS_JOB_FIXTURE";
    const SELECTOR: &str = "windows_process::tests::job_fixture";

    #[test]
    fn job_fixture() {
        match std::env::var(FIXTURE).as_deref() {
            Ok("leader") => {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", SELECTOR])
                    .env(FIXTURE, "descendant")
                    .stdout(Stdio::null())
                    .spawn()
                    .unwrap();
                println!("descendant {}", child.id());
                let _ = child.wait();
            }
            Ok("descendant") => std::thread::sleep(Duration::from_secs(30)),
            _ => {}
        }
    }

    #[tokio::test]
    async fn job_owns_the_leader_and_its_descendant() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", SELECTOR, "--nocapture"])
            .env(FIXTURE, "leader")
            .stdout(Stdio::piped());
        let (mut child, job) = Job::spawn(&mut command).unwrap();
        assert_eq!(pid_alive(child.id().unwrap()), Some(true));
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let descendant = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(line) = lines.next_line().await.unwrap() {
                if let Some((_, pid)) = line.rsplit_once("descendant ") {
                    return pid.parse::<u32>().unwrap();
                }
            }
            panic!("the job leader did not start its descendant");
        })
        .await
        .unwrap();
        let descendant = owned(unsafe { OpenProcess(SYNCHRONIZE, 0, descendant) }).unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(descendant.as_raw_handle(), 0) },
            WAIT_TIMEOUT
        );
        job.terminate();
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.code(), Some(1));
        assert_eq!(
            unsafe { WaitForSingleObject(descendant.as_raw_handle(), 5000) },
            WAIT_OBJECT_0
        );
    }

    #[test]
    fn console_probe_fixture() {
        if std::env::var(FIXTURE).as_deref() == Ok("console-probe") {
            assert!(std::fs::File::open("CONIN$").is_err());
        }
    }

    #[tokio::test]
    async fn managed_children_do_not_inherit_the_launchers_console() {
        let exe = std::env::current_exe().unwrap();
        if std::env::var(FIXTURE).as_deref() != Ok("private-console") {
            // Run the launchers in a fresh console. Even a regression can only
            // open the fixture's input device.
            let mut command = Command::new(&exe);
            command
                .args([
                    "--exact",
                    "windows_process::tests::managed_children_do_not_inherit_the_launchers_console",
                ])
                .env(FIXTURE, "private-console")
                .creation_flags(CREATE_NEW_CONSOLE)
                .kill_on_drop(true)
                .stdin(Stdio::null());
            let output = tokio::time::timeout(Duration::from_secs(20), command.output())
                .await
                .unwrap()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }
        // A positive control proves there is an actual console to inherit.
        assert!(std::fs::File::open("CONIN$").is_ok());
        let probe = || {
            let mut command = std::process::Command::new(&exe);
            command
                .args(["--exact", "windows_process::tests::console_probe_fixture"])
                .env(FIXTURE, "console-probe")
                .stdin(Stdio::null());
            command
        };

        let (mut child, _job) = Job::spawn_std(&mut probe()).unwrap();
        // SAFETY: the child handle remains live until it is reaped below.
        assert_eq!(
            unsafe { WaitForSingleObject(child.as_raw_handle(), 5000) },
            WAIT_OBJECT_0
        );
        assert!(child.wait().unwrap().success());

        let (mut child, _job) = Job::spawn(&mut Command::from(probe())).unwrap();
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success());
    }
}

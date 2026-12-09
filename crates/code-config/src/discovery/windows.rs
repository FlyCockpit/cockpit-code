use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    os::windows::{
        io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
        process::ExitStatusExt,
    },
    path::Path,
    process::ExitStatus,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{
        DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED,
        HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::{
        JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
        Pipes::PeekNamedPipe,
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
            GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
            PROC_THREAD_ATTRIBUTE_PARENT_PROCESS, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
            STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

#[path = "windows/command.rs"]
mod command;
pub(in crate::discovery_process) use command::{locate, on_path};
pub(super) type Pipe = io::PipeReader;

pub(super) struct Child {
    process: OwnedHandle,
    job: OwnedHandle,
}

impl Child {
    pub(super) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let process = self.process.as_raw_handle();
        // A zero-length wait distinguishes a live process from exit code STILL_ACTIVE (259).
        match unsafe { WaitForSingleObject(process, 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                win32(unsafe { GetExitCodeProcess(process, &mut code) })?;
                Ok(Some(ExitStatus::from_raw(code)))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }
}

pub(super) fn terminate(Child { process, job }: Child) {
    // Closing our only job handle terminates its members even if the leader has exited.
    drop(job);
    // Termination can be deferred by pending kernel I/O. Bound the cleanup wait.
    unsafe { WaitForSingleObject(process.as_raw_handle(), 1000) };
}

pub(super) fn spawn(
    argv: &[String],
    overrides: &BTreeMap<String, String>,
    cwd: Option<&Path>,
) -> io::Result<(Child, Pipe, Pipe)> {
    let prepared = command::prepare(argv, overrides, cwd)?;
    // File::open and io::pipe create non-inheritable handles.
    let stdin = File::open(r"\\.\NUL")?;
    let (stdout, stdout_writer) = io::pipe()?;
    let (stderr, stderr_writer) = io::pipe()?;
    let parent = SuspendedParent::new([
        stdin.as_handle(),
        stdout_writer.as_handle(),
        stderr_writer.as_handle(),
    ])?;
    drop((stdin, stdout_writer, stderr_writer));
    Ok((parent.spawn(prepared)?, stdout, stderr))
}

/// Owns the only job handle until a successful launch. Dropping it on any
/// failure kills the helper and releases every stdio copy in its handle table.
struct SuspendedParent {
    job: OwnedHandle,
    helper: OwnedHandle,
    stdio: [HANDLE; 3],
}

impl SuspendedParent {
    fn new(sources: [BorrowedHandle<'_>; 3]) -> io::Result<Self> {
        let job = kill_on_close_job()?;
        let helper = create_suspended(&job, false)?;
        let mut parent = Self {
            job,
            helper,
            stdio: [null_mut(); 3],
        };
        // The only inheritable copies are in a process whose thread never runs.
        let current = unsafe { GetCurrentProcess() };
        for (source, target) in sources.into_iter().zip(&mut parent.stdio) {
            win32(unsafe {
                DuplicateHandle(
                    current,
                    source.as_raw_handle(),
                    parent.helper.as_raw_handle(),
                    target,
                    0,
                    1,
                    DUPLICATE_SAME_ACCESS,
                )
            })?;
        }
        Ok(parent)
    }

    fn spawn(self, prepared: command::Prepared) -> io::Result<Child> {
        let process = self.create_child(prepared)?;
        // Terminating just the helper releases its copies without killing the child.
        let helper = self.helper.as_raw_handle();
        win32(unsafe { TerminateProcess(helper, 0) })?;
        match unsafe { WaitForSingleObject(helper, 1000) } {
            WAIT_OBJECT_0 => Ok(Child {
                process,
                job: self.job,
            }),
            WAIT_TIMEOUT => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "discovery stdio helper did not terminate",
            )),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn create_child(&self, mut prepared: command::Prepared) -> io::Result<OwnedHandle> {
        let parent = [self.helper.as_raw_handle()];
        let mut attributes = Attributes::new(2)?;
        attributes.push(PROC_THREAD_ATTRIBUTE_PARENT_PROCESS, &parent)?;
        attributes.push(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &self.stdio)?;
        let mut startup = startup_info(&mut attributes);
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = self.stdio[0];
        startup.StartupInfo.hStdOutput = self.stdio[1];
        startup.StartupInfo.hStdError = self.stdio[2];
        let mut spawned = PROCESS_INFORMATION::default();
        // The specified parent supplies both the listed handles and the job.
        // The job has no breakaway flags, so the child starts inside it.
        win32(unsafe {
            CreateProcessW(
                prepared.application.as_ptr(),
                prepared.args.as_mut_ptr(),
                null(),
                null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
                prepared.environment.as_ptr().cast(),
                prepared.cwd.as_ptr(),
                &startup.StartupInfo,
                &mut spawned,
            )
        })?;
        Ok(take_process(spawned))
    }
}

fn create_suspended(job: &OwnedHandle, inherit_handles: bool) -> io::Result<OwnedHandle> {
    let application = command::helper_application()?;
    let environment = [0u16; 2];
    let jobs = [job.as_raw_handle()];
    let mut attributes = Attributes::new(1)?;
    attributes.push(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
    let startup = startup_info(&mut attributes);
    let mut spawned = PROCESS_INFORMATION::default();
    // JOB_LIST also covers the interval between creation and taking ownership.
    win32(unsafe {
        CreateProcessW(
            application.as_ptr(),
            null_mut(),
            null(),
            null(),
            i32::from(inherit_handles),
            EXTENDED_STARTUPINFO_PRESENT
                | CREATE_UNICODE_ENVIRONMENT
                | CREATE_NO_WINDOW
                | CREATE_SUSPENDED,
            environment.as_ptr().cast(),
            null(),
            &startup.StartupInfo,
            &mut spawned,
        )
    })?;
    Ok(take_process(spawned))
}

fn take_process(spawned: PROCESS_INFORMATION) -> OwnedHandle {
    // CreateProcessW returned two new handles owned by the caller.
    drop(unsafe { OwnedHandle::from_raw_handle(spawned.hThread) });
    unsafe { OwnedHandle::from_raw_handle(spawned.hProcess) }
}

fn startup_info(attributes: &mut Attributes<'_>) -> STARTUPINFOEXW {
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.lpAttributeList = attributes.as_ptr();
    startup
}

pub(super) fn read(pipe: &mut Pipe, chunk: &mut [u8]) -> io::Result<usize> {
    let mut available = 0;
    let result = win32(unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        )
    });
    match result {
        Ok(()) if available != 0 => {
            // Discovery owns the only read handle. No reader can remove the peeked bytes.
            let len = chunk.len().min(available as usize);
            pipe.read(&mut chunk[..len])
        }
        Ok(()) => Ok(0),
        Err(e)
            if e.raw_os_error().is_some_and(|code| {
                matches!(code as u32, ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)
            }) =>
        {
            Ok(0)
        }
        Err(e) => Err(e),
    }
}

fn kill_on_close_job() -> io::Result<OwnedHandle> {
    let raw = unsafe { CreateJobObjectW(null(), null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    win32(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )
    })?;
    Ok(job)
}

struct Attributes<'a> {
    storage: Vec<usize>,
    // Win32 borrows the handle arrays until DeleteProcThreadAttributeList.
    values: std::marker::PhantomData<&'a [HANDLE]>,
}

impl<'a> Attributes<'a> {
    fn new(count: u32) -> io::Result<Self> {
        let mut size = 0;
        // The first call reports the buffer size and deliberately returns an error.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        win32(unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), count, 0, &mut size)
        })?;
        Ok(Self {
            storage,
            values: std::marker::PhantomData,
        })
    }

    fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.storage.as_mut_ptr().cast()
    }

    fn push(&mut self, attribute: u32, values: &'a [HANDLE]) -> io::Result<()> {
        win32(unsafe {
            UpdateProcThreadAttribute(
                self.as_ptr(),
                0,
                attribute as usize,
                values.as_ptr().cast(),
                size_of_val(values),
                null_mut(),
                null(),
            )
        })
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

fn win32(success: i32) -> io::Result<()> {
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
#[path = "windows/tests.rs"]
mod tests;

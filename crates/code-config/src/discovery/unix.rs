use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Read},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{fs::PermissionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

pub(super) type Pipe = fs::File;

pub(super) fn spawn(
    argv: &[String],
    overrides: &BTreeMap<String, String>,
    cwd: Option<&Path>,
) -> io::Result<(Child, Pipe, Pipe)> {
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .envs(overrides)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child = command.process_group(0).spawn()?;
    let stdout = nonblocking(child.stdout.take().unwrap().into());
    let stderr = nonblocking(child.stderr.take().unwrap().into());
    Ok((child, stdout, stderr))
}

fn nonblocking(pipe: OwnedFd) -> Pipe {
    unsafe {
        let fd = pipe.as_raw_fd();
        libc::fcntl(
            fd,
            libc::F_SETFL,
            libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK,
        );
    }
    pipe.into()
}

pub(super) fn read(pipe: &mut Pipe, chunk: &mut [u8]) -> io::Result<usize> {
    pipe.read(chunk)
}

pub(super) fn terminate(mut child: Child) {
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(in crate::discovery_process) fn on_path(program: &str) -> bool {
    !program.contains('/')
}

pub(in crate::discovery_process) fn locate(
    program: &str,
    overrides: Option<&BTreeMap<String, String>>,
    cwd: &Path,
) -> Option<PathBuf> {
    let executable = |candidate: &PathBuf| {
        fs::metadata(candidate).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if !on_path(program) {
        return Some(cwd.join(program)).filter(executable);
    }
    let path = overrides
        .and_then(|vars| vars.get("PATH").map(Into::into))
        .or_else(|| env::var_os("PATH"));
    env::split_paths(&path?)
        .map(|dir| cwd.join(dir).join(program))
        .find(executable)
}

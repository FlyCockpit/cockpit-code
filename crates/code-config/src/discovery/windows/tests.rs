use super::super::{STDERR_TAIL, STDOUT_LIMIT, run};
use super::*;
use std::{
    env,
    io::Write,
    process::Command,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::System::{
    JobObjects::IsProcessInJob,
    Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE},
};

#[test]
fn a_live_writer_does_not_make_an_empty_pipe_block() {
    let (mut pipe, mut writer) = io::pipe().unwrap();
    let (sent, received) = mpsc::channel();
    let (ready, written) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut bytes = [0; 16];
        sent.send(read(&mut pipe, &mut bytes).unwrap()).unwrap();
        written.recv().unwrap();
        let len = read(&mut pipe, &mut bytes).unwrap();
        assert_eq!(&bytes[..len], b"three");
    });
    assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 0);
    writer.write_all(b"three").unwrap();
    ready.send(()).unwrap();
    reader.join().unwrap();
}

const ROLE: &str = "COCKPIT_DISCOVERY_TEST_CHILD_ROLE";
const CHILD_TEST: &str = concat!(module_path!(), "::discovery_test_child");
const STDOUT_MARKER: &[u8] = b"discovery stdout marker\n";
const STDERR_MARKER: &[u8] = b"discovery stderr marker\n";

fn child_test_name() -> &'static str {
    // libtest uses the module path without the crate name.
    CHILD_TEST.split_once("::").unwrap().1
}

fn child_command(role: &str) -> (Vec<String>, BTreeMap<String, String>) {
    let argv = vec![
        env::current_exe()
            .unwrap()
            .into_os_string()
            .into_string()
            .unwrap(),
        "--exact".into(),
        child_test_name().into(),
        "--nocapture".into(),
    ];
    (argv, BTreeMap::from([(ROLE.into(), role.into())]))
}

#[test]
fn discovery_test_child() {
    match env::var(ROLE).as_deref() {
        Ok("leader") => {
            let child = Command::new(env::current_exe().unwrap())
                .args(["--exact", child_test_name(), "--nocapture"])
                .env(ROLE, "descendant")
                .spawn()
                .unwrap();
            println!("discovery-descendant={}", child.id());
        }
        Ok("descendant") => thread::sleep(Duration::from_secs(20)),
        Ok("capture") => {
            assert_eq!(io::stdin().read(&mut [0]).unwrap(), 0);
            let mut stdout = io::stdout().lock();
            stdout.write_all(STDOUT_MARKER).unwrap();
            stdout.write_all(&vec![b'o'; STDOUT_LIMIT + 1]).unwrap();
            stdout.flush().unwrap();
            let mut stderr = io::stderr().lock();
            stderr.write_all(&vec![b'e'; STDERR_TAIL + 1]).unwrap();
            stderr.write_all(STDERR_MARKER).unwrap();
        }
        _ => {}
    }
}

#[test]
fn discovery_starts_with_closed_stdin_and_captures_bounded_output() {
    let (argv, overrides) = child_command("capture");
    let output = run(&argv, &overrides, None, Duration::from_secs(10), &|| false).unwrap();
    assert!(output.status.unwrap().success());
    assert!(!output.read_failed);
    assert!(output.stdout.over_limit);
    assert_eq!(output.stdout.bytes.len(), STDOUT_LIMIT);
    assert!(
        output
            .stdout
            .bytes
            .windows(STDOUT_MARKER.len())
            .any(|w| w == STDOUT_MARKER)
    );
    assert!(output.stderr.over_limit);
    assert_eq!(output.stderr.bytes.len(), STDERR_TAIL);
    assert!(output.stderr.bytes.ends_with(STDERR_MARKER));
}

#[test]
fn unrelated_launch_cannot_inherit_discovery_writers() {
    let stdin = File::open(r"\\.\NUL").unwrap();
    let (mut stdout, stdout_writer) = io::pipe().unwrap();
    let (mut stderr, stderr_writer) = io::pipe().unwrap();
    let parent = SuspendedParent::new([
        stdin.as_handle(),
        stdout_writer.as_handle(),
        stderr_writer.as_handle(),
    ])
    .unwrap();

    // Pause discovery after preparing inheritance. On another thread, launch
    // a process with unrestricted inheritance and leave it alive for the check.
    let unrelated_job = kill_on_close_job().unwrap();
    let unrelated = thread::scope(|scope| {
        scope
            .spawn(|| create_suspended(&unrelated_job, true))
            .join()
            .unwrap()
            .unwrap()
    });
    drop((stdin, stdout_writer, stderr_writer));

    let (argv, overrides) = child_command("short");
    let mut child = parent
        .spawn(command::prepare(&argv, &overrides, None).unwrap())
        .unwrap();
    assert_eq!(
        unsafe { WaitForSingleObject(child.process.as_raw_handle(), 5000) },
        WAIT_OBJECT_0
    );
    assert!(child.try_wait().unwrap().unwrap().success());
    assert_eq!(
        unsafe { WaitForSingleObject(unrelated.as_raw_handle(), 0) },
        WAIT_TIMEOUT
    );
    assert_pipe_closed(&mut stdout);
    assert_pipe_closed(&mut stderr);
}

#[test]
fn failed_discovery_launch_releases_helper_and_pipe_writers() {
    let stdin = File::open(r"\\.\NUL").unwrap();
    let (mut pipe, writer) = io::pipe().unwrap();
    let parent =
        SuspendedParent::new([stdin.as_handle(), writer.as_handle(), writer.as_handle()]).unwrap();
    let helper = parent.helper.try_clone().unwrap();
    drop(writer);
    let (argv, overrides) = child_command("short");
    let mut prepared = command::prepare(&argv, &overrides, None).unwrap();
    prepared.application = vec![0];
    prepared.args = vec![0];
    assert!(parent.spawn(prepared).is_err());
    assert_eq!(
        unsafe { WaitForSingleObject(helper.as_raw_handle(), 5000) },
        WAIT_OBJECT_0
    );
    assert_pipe_closed(&mut pipe);
}

fn assert_pipe_closed(pipe: &mut Pipe) {
    // Drain the test harness's small output, then probe without waiting for EOF.
    read(pipe, &mut [0; 4096]).unwrap();
    let result = win32(unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
        )
    });
    let error = result.expect_err("a pipe writer is still open");
    assert!(matches!(
        error.raw_os_error().map(|code| code as u32),
        Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)
    ));
}

#[test]
fn job_keeps_and_terminates_a_descendant_after_the_leader_exits() {
    let (argv, overrides) = child_command("leader");
    let (mut child, mut stdout, _stderr) = spawn(&argv, &overrides, None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut output = Vec::new();
    let pid = loop {
        let mut chunk = [0; 4096];
        let len = read(&mut stdout, &mut chunk).unwrap();
        output.extend_from_slice(&chunk[..len]);
        let pid = String::from_utf8_lossy(&output)
            .split_terminator('\n')
            .find_map(|line| {
                line.strip_prefix("discovery-descendant=")?
                    .trim_end()
                    .parse::<u32>()
                    .ok()
            });
        if let (Some(pid), Some(status)) = (pid, child.try_wait().unwrap()) {
            assert!(status.success());
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "discovery test leader did not exit"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let descendant = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    assert!(!descendant.is_null(), "{}", io::Error::last_os_error());
    let descendant = unsafe { OwnedHandle::from_raw_handle(descendant) };
    let mut in_job = 0;
    win32(unsafe {
        IsProcessInJob(
            descendant.as_raw_handle(),
            child.job.as_raw_handle(),
            &mut in_job,
        )
    })
    .unwrap();
    assert_ne!(in_job, 0);
    assert_eq!(
        unsafe { WaitForSingleObject(descendant.as_raw_handle(), 0) },
        WAIT_TIMEOUT
    );
    assert_eq!(read(&mut stdout, &mut [0; 16]).unwrap(), 0);
    terminate(child);
    assert_eq!(
        unsafe { WaitForSingleObject(descendant.as_raw_handle(), 5000) },
        WAIT_OBJECT_0
    );
}

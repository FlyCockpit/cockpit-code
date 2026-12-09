use super::super::*;
use code_config::windows_acl::{Destination, Security};
use std::{fs, os::windows::ffi::OsStrExt, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
            SetNamedSecurityInfoW,
        },
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
    },
};

const PRIVATE: &str = "D:P(A;;FA;;;OW)(A;;FA;;;BA)(A;;FA;;;SY)";
const SHARED: &str = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;GR;;;WD)";

fn set_protected_dacl(path: &Path, sddl: &str) {
    let mut path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let sddl: Vec<_> = sddl.encode_utf16().chain([0]).collect();
    let mut descriptor = null_mut();
    // SAFETY: the strings are NUL-terminated and the outputs are writable.
    unsafe {
        assert_ne!(
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            ),
            0
        );
        let (mut present, mut dacl, mut defaulted) = (0, null_mut(), 0);
        assert_ne!(
            GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted),
            0
        );
        assert_ne!(present, 0);
        let status = SetNamedSecurityInfoW(
            path.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl,
            null_mut(),
        );
        LocalFree(descriptor);
        assert_eq!(status, 0, "setting test DACL failed");
    }
}

fn project() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    set_protected_dacl(&root, SHARED);
    (dir, root)
}

fn restricted_file(root: &Path) -> PathBuf {
    let target = root.join("target.txt");
    fs::write(&target, "before").unwrap();
    set_protected_dacl(&target, PRIVATE);
    target
}

struct InspectStaging {
    target: PathBuf,
    change_dacl: bool,
}

#[async_trait]
impl PermissionGate for InspectStaging {
    async fn authorize(&self, _: &PreparedOperation, _: &CancellationToken) -> Result<()> {
        Ok(())
    }

    fn commit(&self, action: Box<dyn FnOnce() -> Result<()> + Send + '_>) -> Result<()> {
        let parent = self.target.parent().unwrap();
        let mut staged = fs::read_dir(parent)?
            .map(|entry| entry.map(|entry| entry.path()))
            .filter(|path| path.as_ref().map_or(true, |path| path != &self.target));
        let staged_path = staged.next().expect("staging file is missing")?;
        assert!(staged.next().is_none());
        let moved = parent.join("moved.tmp");
        assert!(fs::rename(&staged_path, &moved).is_err());
        assert!(!moved.exists());
        assert!(
            fs::OpenOptions::new()
                .write(true)
                .open(&staged_path)
                .is_err()
        );
        let staged_file = fs::File::open(&staged_path)?;
        let original = Security::read(&fs::File::open(&self.target)?)?;
        original.verify_replacement(&staged_file)?;
        if self.change_dacl {
            set_protected_dacl(&self.target, &format!("{PRIVATE}(A;;GR;;;WD)"));
            assert!(
                original
                    .verify_replacement(&fs::File::open(&self.target)?)
                    .is_err()
            );
        }
        action()
    }
}

async fn run(tools: &ToolBox, name: &str, arguments: Value) -> ToolOutput {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    tools
        .execute(
            ToolCall {
                id: uuid::Uuid::new_v4().to_string(),
                name: name.into(),
                arguments,
                complete: true,
            },
            CancellationToken::new(),
            Arc::new(CommitBarrier::default()),
            &tx,
        )
        .await
}

#[tokio::test]
async fn write_and_edit_preserve_the_protected_staging_and_published_descriptor() {
    let (_dir, root) = project();
    let target = restricted_file(&root);
    let original = Security::read(&fs::File::open(&target).unwrap()).unwrap();
    let tools = ToolBox::new(
        root,
        Arc::new(InspectStaging {
            target: target.clone(),
            change_dacl: false,
        }),
    );
    let read = run(&tools, "read", json!({"path":"target.txt"})).await;
    assert!(!read.is_error, "{}", read.output);
    for (name, args, expected) in [
        (
            "write",
            json!({"path":"target.txt","content":"written"}),
            "written",
        ),
        (
            "edit",
            json!({"path":"target.txt","old_string":"written","new_string":"edited"}),
            "edited",
        ),
    ] {
        let output = run(&tools, name, args).await;
        assert!(!output.is_error, "{}", output.output);
        assert_eq!(fs::read_to_string(&target).unwrap(), expected);
        original
            .verify_replacement(&fs::File::open(&target).unwrap())
            .unwrap();
    }
}

#[tokio::test]
async fn write_rejects_a_descriptor_change_after_staging() {
    let (_dir, root) = project();
    let target = restricted_file(&root);
    let tools = ToolBox::new(
        root.clone(),
        Arc::new(InspectStaging {
            target: target.clone(),
            change_dacl: true,
        }),
    );
    let read = run(&tools, "read", json!({"path":"target.txt"})).await;
    assert!(!read.is_error, "{}", read.output);
    let output = run(
        &tools,
        "write",
        json!({"path":"target.txt","content":"written"}),
    )
    .await;
    assert!(
        output.is_error && output.output.contains("file access policy changed"),
        "{}",
        output.output
    );
    assert_eq!(fs::read(&target).unwrap(), b"before");
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
}

#[tokio::test]
async fn new_write_inherits_the_normal_directory_descriptor() {
    let (_dir, root) = project();
    let control = root.join("control.txt");
    fs::write(&control, "control").unwrap();
    let inherited = Security::read(&fs::File::open(control).unwrap()).unwrap();
    let tools = ToolBox::new(root.clone(), Arc::new(YoloGate));
    let output = run(&tools, "write", json!({"path":"new.txt","content":"new"})).await;
    assert!(!output.is_error, "{}", output.output);
    let target = root.join("new.txt");
    assert_eq!(fs::read(&target).unwrap(), b"new");
    inherited
        .verify_replacement(&fs::File::open(target).unwrap())
        .unwrap();
}

#[tokio::test]
async fn write_rejects_an_existing_hard_link() {
    let (_dir, root) = project();
    let target = restricted_file(&root);
    let link = root.join("linked.txt");
    fs::hard_link(&target, &link).unwrap();
    let tools = ToolBox::new(root, Arc::new(YoloGate));
    let read = run(&tools, "read", json!({"path":"linked.txt"})).await;
    assert!(!read.is_error, "{}", read.output);
    let output = run(
        &tools,
        "write",
        json!({"path":"linked.txt","content":"written"}),
    )
    .await;
    assert!(
        output.is_error && output.output.contains("one name"),
        "{}",
        output.output
    );
    assert_eq!(fs::read(&target).unwrap(), b"before");
    assert_eq!(fs::read(&link).unwrap(), b"before");
}

#[tokio::test]
#[ignore = "requires Windows Developer Mode or the symbolic-link privilege"]
async fn write_rejects_an_existing_file_reparse_point() {
    let (_dir, root) = project();
    let target = restricted_file(&root);
    let link = root.join("linked.txt");
    std::os::windows::fs::symlink_file(&target, &link).unwrap();
    assert!(
        Destination::new(&link, false)
            .unwrap()
            .capture(false)
            .is_err()
    );
    let tools = ToolBox::new(root, Arc::new(YoloGate));
    let read = run(&tools, "read", json!({"path":"target.txt"})).await;
    assert!(!read.is_error, "{}", read.output);
    let output = run(
        &tools,
        "write",
        json!({"path":"linked.txt","content":"written"}),
    )
    .await;
    assert!(output.is_error);
    assert_eq!(fs::read(target).unwrap(), b"before");
    assert!(fs::symlink_metadata(link).unwrap().is_symlink());
}

#[test]
fn deleted_file_can_be_restored_with_its_captured_policy() {
    let (_dir, root) = project();
    let target = restricted_file(&root);
    let destination = Destination::new(&target, false).unwrap();
    let baseline = destination.capture(false).unwrap().unwrap().into_security();
    fs::remove_file(&target).unwrap();
    let staged = destination.stage(None, Some(&baseline)).unwrap();
    baseline.verify_replacement(staged.as_file()).unwrap();
    staged.as_file().write_all(b"restored").unwrap();
    staged.publish().unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"restored");
    baseline
        .verify_replacement(&fs::File::open(&target).unwrap())
        .unwrap();
}

#[test]
fn capture_refuses_to_replace_a_file_with_a_named_stream() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.txt");
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    fs::write(&path, "original").unwrap();
    fs::write(&stream, "provenance").unwrap();

    let destination = Destination::new(&path, false).unwrap();
    let error = destination
        .capture(false)
        .err()
        .expect("named stream refused");
    assert!(error.to_string().contains("named data streams"), "{error}");
    assert_eq!(fs::read_to_string(path).unwrap(), "original");
    assert_eq!(fs::read_to_string(stream).unwrap(), "provenance");
}

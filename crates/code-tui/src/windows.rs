use std::{
    ffi::{OsStr, OsString},
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsHandle, AsRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::Path,
    process::{Command, Stdio},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
    System::{
        Console::{
            CONSOLE_SCREEN_BUFFER_INFOEX, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT,
            FlushConsoleInputBuffer, GetConsoleMode, GetConsoleScreenBufferInfoEx, SetConsoleMode,
        },
        Threading::CREATE_NO_WINDOW,
    },
    UI::{
        Shell::{CommandLineToArgvW, ShellExecuteW},
        WindowsAndMessaging::SW_SHOWNORMAL,
    },
};

pub(crate) struct EarlyInput(Option<(OwnedHandle, u32)>);

impl EarlyInput {
    pub(crate) fn begin() -> Self {
        fn suspend_echo() -> Option<(OwnedHandle, u32)> {
            let input = io::stdin().as_handle().try_clone_to_owned().ok()?;
            let mut saved = 0;
            // SAFETY: the cloned handle stays open and the mode pointer is valid.
            unsafe {
                if GetConsoleMode(input.as_raw_handle(), &mut saved) == 0
                    || SetConsoleMode(
                        input.as_raw_handle(),
                        saved & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT),
                    ) == 0
                {
                    return None;
                }
            }
            Some((input, saved))
        }
        Self(suspend_echo())
    }

    pub(crate) fn end(self) -> Vec<u8> {
        // Crossterm consumes the original console records once it starts.
        // Leaving them queued preserves modifiers and non-character keys.
        drop(self);
        vec![]
    }
}

impl Drop for EarlyInput {
    fn drop(&mut self) {
        if let Some((input, saved)) = &self.0 {
            // SAFETY: the handle and mode came from this console.
            unsafe { SetConsoleMode(input.as_raw_handle(), *saved) };
        }
    }
}

pub(crate) fn flush_input() {
    // SAFETY: the borrowed stdin handle is live for the call.
    unsafe { FlushConsoleInputBuffer(io::stdin().as_raw_handle()) };
}

pub(crate) fn background_luma() -> Option<f32> {
    let mut info = CONSOLE_SCREEN_BUFFER_INFOEX {
        cbSize: size_of::<CONSOLE_SCREEN_BUFFER_INFOEX>() as u32,
        ..Default::default()
    };
    // SAFETY: the output handle and correctly sized buffer are live.
    if unsafe { GetConsoleScreenBufferInfoEx(io::stdout().as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    let rgb = info.ColorTable[usize::from((info.wAttributes >> 4) & 0x0f)];
    let red = (rgb & 0xff) as f32;
    let green = ((rgb >> 8) & 0xff) as f32;
    let blue = ((rgb >> 16) & 0xff) as f32;
    Some((0.2126 * red + 0.7152 * green + 0.0722 * blue) / 255.0)
}

pub(crate) fn fill_random(bytes: &mut [u8; 10]) -> bool {
    // SAFETY: the system RNG requires no provider handle and writes the given buffer.
    unsafe {
        BCryptGenRandom(
            null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        ) == 0
    }
}

pub(crate) fn shell_command(script: &str) -> Command {
    let shell = std::env::var_os("COMSPEC")
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| "cmd.exe".into());
    let mut command = Command::new(shell);
    // cmd /S strips the enclosing quotes, then interprets the user's script.
    command
        .args(["/D", "/S", "/C"])
        .raw_arg(format!("\"{script}\""));
    command
}

pub(crate) fn editor_command(editor: &str) -> io::Result<Command> {
    let args = editor_args(editor)?;
    let (program, args) = args
        .split_first()
        .filter(|(program, _)| !program.is_empty())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut command = Command::new(program);
    command.args(args);
    Ok(command)
}

fn editor_args(editor: &str) -> io::Result<Vec<OsString>> {
    let editor = editor.trim();
    if editor.is_empty() || editor.contains('\0') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let editor: Vec<u16> = editor.encode_utf16().chain([0]).collect();
    let mut count = 0;
    // SAFETY: editor is NUL-terminated and count is writable.
    let args = unsafe { CommandLineToArgvW(editor.as_ptr(), &mut count) };
    if args.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the API returns count pointers to NUL-terminated arguments in
    // a single allocation which we free after copying the strings.
    let values = unsafe {
        let values = (0..count as usize)
            .map(|i| {
                let value = *args.add(i);
                let len = (0..).take_while(|&j| *value.add(j) != 0).count();
                OsString::from_wide(std::slice::from_raw_parts(value, len))
            })
            .collect();
        LocalFree(args.cast());
        values
    };
    Ok(values)
}

pub(crate) fn open(target: &OsStr) -> Result<(), String> {
    let mut target: Vec<u16> = target.encode_wide().collect();
    if target.contains(&0) {
        return Err("path or URL contains NUL".into());
    }
    target.push(0);
    // SAFETY: target is NUL-terminated and stays live for the call.
    let status = unsafe {
        ShellExecuteW(
            null_mut(),
            null(),
            target.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if status > 32 {
        Ok(())
    } else {
        Err(format!(
            "could not open path or URL (Windows shell error {status})"
        ))
    }
}

pub(crate) fn open_attachment(path: &Path) -> Result<(), String> {
    let path = path.canonicalize().map_err(|err| err.to_string())?;
    let extension = path
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "heic" | "pdf"
        | "mp3" | "wav" | "m4a" | "ogg" | "flac" | "aac" | "opus" | "mp4" | "mov" | "webm"
        | "mkv" | "avi" | "m4v" => open(path.as_os_str()),
        // ShellExecute also launches executables and shell links. Text
        // and other attachment types are viewed directly in Notepad.
        _ => Command::new("notepad.exe")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|err| err.to_string()),
    }
}

pub(crate) fn clipboard_image(path: &Path) -> bool {
    const SAVE: &str = r#"
        $ErrorActionPreference = 'Stop'
        Add-Type -AssemblyName System.Windows.Forms
        $image = [System.Windows.Forms.Clipboard]::GetImage()
        if ($null -eq $image) { exit 1 }
        try {
            $image.Save($env:COCKPIT_CLIPBOARD_IMAGE, [System.Drawing.Imaging.ImageFormat]::Png)
        } finally { $image.Dispose() }
    "#;
    Command::new("powershell.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            SAVE,
        ])
        .env("COCKPIT_CLIPBOARD_IMAGE", path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_preserves_spaces_and_passes_metacharacters_as_arguments() {
        let cmd = editor_command(r#""C:\Program Files\Editor\edit.exe" --wait "a & b""#).unwrap();
        assert_eq!(cmd.get_program(), r"C:\Program Files\Editor\edit.exe");
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["--wait", "a & b"]);
        assert!(editor_command(" ").is_err());
        assert!(editor_command("editor\0hidden").is_err());
    }
}

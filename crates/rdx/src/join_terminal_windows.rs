use super::code_entry::{self, CodeEntry, Step};
use rdx_control::client_owner::wire::PairingCode;
use std::{
    fs::File,
    io::{self, Write},
    sync::atomic::{AtomicBool, Ordering},
};
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE},
    System::Console::{
        FlushConsoleInputBuffer, GetConsoleMode, GetStdHandle, SetConsoleCtrlHandler,
        SetConsoleMode, CTRL_BREAK_EVENT, CTRL_C_EVENT, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT,
        ENABLE_PROCESSED_INPUT, ENABLE_VIRTUAL_TERMINAL_INPUT, INPUT_RECORD, KEY_EVENT,
        STD_INPUT_HANDLE,
    },
    System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
};

static CANCELLED: AtomicBool = AtomicBool::new(false);
static CAPTURED: AtomicBool = AtomicBool::new(false);
/// Raw key reading for the code prompt: no console echo or line editing, and no VT input
/// sequences, so arrow keys stay out of the code.
const CODE_MODE_CLEARED: u32 =
    ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_VIRTUAL_TERMINAL_INPUT;
const CONSOLE_READ_NOWAIT: u16 = 0x0002;
const MAX_PICKER_LINE: usize = 256;
/// Input records handled per read. Typing and paste queue a key-down and a key-up for each
/// character, plus Shift events around uppercase ones, so this leaves room for a whole
/// pasted line while still bounding one read.
const MAX_RECORDS_PER_READ: usize = 256;
const ESCAPE: u16 = 0x1b;
type ReadConsoleInputExW =
    unsafe extern "system" fn(HANDLE, *mut INPUT_RECORD, u32, *mut u32, u16) -> i32;

unsafe extern "system" fn cancel(event: u32) -> i32 {
    if event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT {
        CANCELLED.store(true, Ordering::Release);
        1
    } else {
        0
    }
}

/// One console input record, as the prompts see it.
enum Input {
    /// The input queue is empty.
    Empty,
    /// A record that carries no character: key-up, a modifier key, focus or mouse events.
    Ignored,
    Key(u16),
}

enum State {
    Idle,
    Choosing(Vec<u8>),
    ReadingCode(CodeEntry),
}

pub struct Terminal {
    pub alive: bool,
    launcher: Option<super::launcher_owner::LauncherOwner>,
    console: HANDLE,
    /// The console's own screen, like the Unix terminal device: echo goes where the keys
    /// are typed even when standard output is redirected.
    screen: File,
    read_input: ReadConsoleInputExW,
    original_mode: u32,
    normal_mode: u32,
    state: State,
}

impl Terminal {
    pub fn capture(launcher: Option<super::launcher_owner::LauncherOwner>) -> io::Result<Self> {
        if CAPTURED.swap(true, Ordering::AcqRel) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "The terminal is already owned by RDX.",
            ));
        }
        let result = Self::capture_console(launcher);
        if result.is_err() {
            CAPTURED.store(false, Ordering::Release);
        }
        result
    }

    fn capture_console(launcher: Option<super::launcher_owner::LauncherOwner>) -> io::Result<Self> {
        check_owner(&launcher)?;
        let console = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if console.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Joining needs an interactive Windows console.",
            ));
        }
        if console == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut original_mode = 0;
        if unsafe { GetConsoleMode(console, &mut original_mode) } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Joining needs an interactive Windows console.",
            ));
        }
        let screen = File::options()
            .read(true)
            .write(true)
            .open("CONOUT$")
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Joining needs an interactive Windows console.",
                )
            })?;
        let read_input = load_nonblocking_reader()?;
        CANCELLED.store(false, Ordering::Release);
        if unsafe { SetConsoleCtrlHandler(Some(cancel), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let normal_mode = original_mode | ENABLE_PROCESSED_INPUT;
        if unsafe { SetConsoleMode(console, normal_mode) } == 0 {
            let error = io::Error::last_os_error();
            unsafe { SetConsoleCtrlHandler(Some(cancel), 0) };
            return Err(error);
        }
        let mut terminal = Self {
            alive: true,
            launcher,
            console,
            screen,
            read_input,
            original_mode,
            normal_mode,
            state: State::Idle,
        };
        terminal.check()?;
        Ok(terminal)
    }

    pub fn check(&mut self) -> io::Result<()> {
        if !self.alive || CANCELLED.load(Ordering::Acquire) || check_owner(&self.launcher).is_err()
        {
            return self.end();
        }
        if matches!(self.state, State::Idle) {
            for _ in 0..MAX_RECORDS_PER_READ {
                if matches!(self.next_input()?, Input::Empty) {
                    break;
                }
            }
        }
        if CANCELLED.load(Ordering::Acquire) || check_owner(&self.launcher).is_err() {
            return self.end();
        }
        Ok(())
    }

    pub fn poll(&mut self) -> io::Result<bool> {
        match self.check() {
            Ok(()) => Ok(self.alive),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Starts a host choice after discarding keys typed before the list was shown.
    pub fn begin_picker(&mut self) -> io::Result<bool> {
        self.end_code();
        self.state = State::Idle;
        if !self.poll()? {
            return Ok(false);
        }
        self.flush_input()?;
        self.state = State::Choosing(Vec::new());
        Ok(true)
    }

    pub fn end_picker(&mut self) {
        if matches!(self.state, State::Choosing(_)) {
            self.state = State::Idle;
        }
    }

    /// Reads console keys into the picker line without blocking. Raw console input bypasses
    /// the console's own echo, so accepted keys are echoed here.
    pub fn read_line(&mut self) -> io::Result<Option<String>> {
        if !self.poll()? {
            return Ok(None);
        }
        for _ in 0..MAX_RECORDS_PER_READ {
            let key = match self.next_input()? {
                Input::Empty => break,
                Input::Ignored => continue,
                Input::Key(key) => key,
            };
            let State::Choosing(line) = &mut self.state else {
                return Ok(None);
            };
            let edit = picker_key(line, key);
            echo(&self.screen, edit.echo)?;
            if edit.line.is_some() {
                return Ok(edit.line);
            }
        }
        Ok(None)
    }

    pub fn begin_code(&mut self) -> io::Result<()> {
        self.check()?;
        if !matches!(self.state, State::Idle) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A pairing code prompt is already active.",
            ));
        }
        self.flush_input()?;
        if unsafe { SetConsoleMode(self.console, self.normal_mode & !CODE_MODE_CLEARED) } == 0 {
            return Err(io::Error::last_os_error());
        }
        self.state = State::ReadingCode(CodeEntry::default());
        Ok(())
    }

    /// Reads console keys without blocking and echoes them in the host's `XXXX-XXXX`
    /// form. Enter returns the code only once all eight characters are in.
    pub fn poll_code(&mut self) -> io::Result<Option<PairingCode>> {
        self.check()?;
        if !matches!(self.state, State::ReadingCode(_)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "No pairing code prompt is active.",
            ));
        }
        let mut echo = code_entry::Echo::default();
        let mut step = Step::Editing;
        for _ in 0..MAX_RECORDS_PER_READ {
            let key = match self.next_input()? {
                Input::Empty => break,
                // Virtual terminal input is off, so Escape never starts a key sequence here
                // and must not swallow the character after it.
                Input::Ignored | Input::Key(ESCAPE) => continue,
                Input::Key(key) => key,
            };
            let State::ReadingCode(entry) = &mut self.state else {
                break;
            };
            step = entry.key(key, &mut echo);
            if !matches!(step, Step::Editing) {
                break;
            }
        }
        if let State::ReadingCode(entry) = &mut self.state {
            entry.end_batch();
        }
        write_screen(&self.screen, echo.bytes())?;
        match step {
            Step::Editing => Ok(None),
            Step::Submitted(code) => {
                self.end_code();
                if !self.alive {
                    return Err(io::Error::other("Could not restore console input mode."));
                }
                Ok(Some(code))
            }
            Step::Cancelled => self.end(),
        }
    }

    pub fn end_code(&mut self) {
        let State::ReadingCode(entry) = &self.state else {
            return;
        };
        // Whatever prints next (expiry, cancellation, a retry) belongs on its own line.
        // This is cosmetic, so a console that refuses it must not stop the input mode from
        // being restored.
        if entry.has_visible_input() {
            let _ = write_screen(&self.screen, b"\r\n");
        }
        self.state = State::Idle;
        if unsafe { SetConsoleMode(self.console, self.normal_mode) } == 0 {
            self.alive = false;
        }
    }

    fn flush_input(&self) -> io::Result<()> {
        if unsafe { FlushConsoleInputBuffer(self.console) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn next_input(&mut self) -> io::Result<Input> {
        if CANCELLED.load(Ordering::Acquire) || check_owner(&self.launcher).is_err() {
            return self.end();
        }
        let mut event = INPUT_RECORD::default();
        let mut count = 0;
        if unsafe {
            (self.read_input)(self.console, &mut event, 1, &mut count, CONSOLE_READ_NOWAIT)
        } == 0
        {
            let error = io::Error::last_os_error();
            unsafe { std::ptr::write_volatile(&mut event, INPUT_RECORD::default()) };
            return Err(error);
        }
        if CANCELLED.load(Ordering::Acquire) || check_owner(&self.launcher).is_err() {
            unsafe { std::ptr::write_volatile(&mut event, INPUT_RECORD::default()) };
            return self.end();
        }
        let input = if count == 0 {
            Input::Empty
        } else if event.EventType as u32 == KEY_EVENT {
            let record = unsafe { event.Event.KeyEvent };
            match unsafe { record.uChar.UnicodeChar } {
                key if record.bKeyDown != 0 && key != 0 => Input::Key(key),
                _ => Input::Ignored,
            }
        } else {
            Input::Ignored
        };
        unsafe { std::ptr::write_volatile(&mut event, INPUT_RECORD::default()) };
        Ok(input)
    }

    fn end<T>(&mut self) -> io::Result<T> {
        self.end_code();
        self.alive = false;
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "RDX join was canceled.",
        ))
    }
}

fn load_nonblocking_reader() -> io::Result<ReadConsoleInputExW> {
    // Microsoft documents this export without an import library.
    let module = unsafe { GetModuleHandleW(windows_sys::w!("kernel32.dll")) };
    if module.is_null() {
        return Err(io::Error::last_os_error());
    }
    let address = unsafe { GetProcAddress(module, windows_sys::s!("ReadConsoleInputExW")) }
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "Nonblocking console input is unavailable.",
            )
        })?;
    Ok(unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, ReadConsoleInputExW>(address)
    })
}

fn check_owner(launcher: &Option<super::launcher_owner::LauncherOwner>) -> io::Result<()> {
    if launcher.as_ref().is_some_and(|owner| !owner.alive()) {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "RDX join was canceled.",
        ))
    } else {
        Ok(())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.end_code();
        unsafe {
            SetConsoleMode(self.console, self.original_mode);
            SetConsoleCtrlHandler(Some(cancel), 0);
        }
        CAPTURED.store(false, Ordering::Release);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Echo {
    Nothing,
    Key(u8),
    Erase,
    Newline,
}

struct PickerEdit {
    line: Option<String>,
    echo: Echo,
}

/// Applies one key to the bounded picker line; Enter completes it.
fn picker_key(line: &mut Vec<u8>, key: u16) -> PickerEdit {
    let edit = |echo| PickerEdit { line: None, echo };
    match key {
        13 | 10 => {
            let value = String::from_utf8_lossy(line).trim().to_owned();
            line.clear();
            PickerEdit {
                line: Some(value),
                echo: Echo::Newline,
            }
        }
        8 if line.pop().is_some() => edit(Echo::Erase),
        32..=126 if line.len() < MAX_PICKER_LINE => {
            let byte = key as u8;
            line.push(byte);
            edit(Echo::Key(byte))
        }
        _ => edit(Echo::Nothing),
    }
}

fn echo(screen: &File, echo: Echo) -> io::Result<()> {
    let key;
    let bytes: &[u8] = match echo {
        Echo::Nothing => return Ok(()),
        Echo::Key(byte) => {
            key = [byte];
            &key
        }
        Echo::Erase => b"\x08 \x08",
        Echo::Newline => b"\r\n",
    };
    write_screen(screen, bytes)
}

fn write_screen(mut screen: &File, bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    screen.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read,
        process::{Child, Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn owner_process_helper() {
        if std::env::var_os("RDX_TERMINAL_OWNER_TEST").is_some() {
            let _ = io::stdin().read_to_end(&mut Vec::new());
        }
    }

    struct TestChild(Child);

    impl TestChild {
        fn spawn() -> Self {
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "join_terminal::tests::owner_process_helper"])
                .env("RDX_TERMINAL_OWNER_TEST", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            Self(child)
        }

        fn end(&mut self) {
            self.0.stdin.take();
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Some(status) = self.0.try_wait().unwrap() {
                    assert!(status.success());
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
            self.0.kill().unwrap();
            self.0.wait().unwrap();
            panic!("The terminal owner test process did not exit after stdin closed.");
        }
    }

    impl Drop for TestChild {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    #[test]
    fn launcher_loss_interrupts_terminal_waits() {
        let mut parent = TestChild::spawn();
        let wrapper = TestChild::spawn();
        let owner = super::super::launcher_owner::LauncherOwner::test_from_processes(
            wrapper.0.id(),
            parent.0.id(),
        )
        .unwrap();
        let launcher = Some(owner);
        assert!(check_owner(&launcher).is_ok());
        parent.end();
        assert_eq!(
            check_owner(&launcher).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert!(check_owner(&launcher).is_err());
    }

    #[test]
    fn picker_lines_are_bounded_editable_and_echoed() {
        let mut line = Vec::new();
        for key in "  2".encode_utf16() {
            assert!(picker_key(&mut line, key).line.is_none());
        }
        assert_eq!(picker_key(&mut line, u16::from(b'x')).echo, Echo::Key(b'x'));
        assert_eq!(picker_key(&mut line, 8).echo, Echo::Erase);
        let done = picker_key(&mut line, 13);
        assert_eq!(done.line.as_deref(), Some("2"));
        assert_eq!(done.echo, Echo::Newline);
        assert!(line.is_empty());
        assert_eq!(picker_key(&mut line, 8).echo, Echo::Nothing);
        assert_eq!(picker_key(&mut line, 0x00e9).echo, Echo::Nothing);
        for _ in 0..MAX_PICKER_LINE + 8 {
            picker_key(&mut line, u16::from(b'9'));
        }
        assert_eq!(line.len(), MAX_PICKER_LINE);
        assert_eq!(
            picker_key(&mut line, 10).line.unwrap().len(),
            MAX_PICKER_LINE
        );
    }

    #[test]
    fn documented_nonblocking_console_reader_export_resolves() {
        load_nonblocking_reader().unwrap();
    }

    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    const CONSOLE_CODE_TEST: &str = "RDX_CONSOLE_CODE_TEST";

    const VK_SHIFT: u16 = 0x10;

    fn key_record(is_down: bool, virtual_key: u16, unit: u16) -> INPUT_RECORD {
        use windows_sys::Win32::System::Console::KEY_EVENT_RECORD;
        let mut record = INPUT_RECORD {
            EventType: KEY_EVENT as u16,
            ..Default::default()
        };
        record.Event.KeyEvent = KEY_EVENT_RECORD {
            bKeyDown: i32::from(is_down),
            wRepeatCount: 1,
            wVirtualKeyCode: virtual_key,
            ..Default::default()
        };
        record.Event.KeyEvent.uChar.UnicodeChar = unit;
        record
    }

    /// Queues keys the way conhost delivers typing and paste: a key-down and a key-up for
    /// every character, with Shift pressed and released around uppercase letters.
    fn inject_keys(console: HANDLE, keys: &str) {
        use windows_sys::Win32::System::Console::WriteConsoleInputW;
        let mut records = Vec::new();
        for unit in keys.encode_utf16() {
            let is_shifted = u8::try_from(unit).is_ok_and(|byte| byte.is_ascii_uppercase());
            if is_shifted {
                records.push(key_record(true, VK_SHIFT, 0));
            }
            records.push(key_record(true, 0, unit));
            records.push(key_record(false, 0, unit));
            if is_shifted {
                records.push(key_record(false, VK_SHIFT, 0));
            }
        }
        let mut written = 0;
        let count = u32::try_from(records.len()).unwrap();
        assert_ne!(
            unsafe { WriteConsoleInputW(console, records.as_ptr(), count, &mut written) },
            0
        );
        assert_eq!(written, count);
    }

    fn console_text() -> String {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Console::{
            GetConsoleScreenBufferInfo, ReadConsoleOutputCharacterW, CONSOLE_SCREEN_BUFFER_INFO,
            COORD,
        };
        let screen = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONOUT$")
            .unwrap();
        let output = screen.as_raw_handle();
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        assert_ne!(unsafe { GetConsoleScreenBufferInfo(output, &mut info) }, 0);
        let cells = usize::try_from(info.dwSize.X).unwrap()
            * usize::try_from(info.dwCursorPosition.Y + 1).unwrap();
        let mut text = vec![0u16; cells];
        let mut read = 0;
        assert_ne!(
            unsafe {
                ReadConsoleOutputCharacterW(
                    output,
                    text.as_mut_ptr(),
                    u32::try_from(cells).unwrap(),
                    COORD { X: 0, Y: 0 },
                    &mut read,
                )
            },
            0
        );
        String::from_utf16_lossy(&text[..usize::try_from(read).unwrap()])
    }

    /// The child inherits the test runner's pipes, so point its standard input at the new
    /// console itself. Standard output goes to NUL, as when a join's output is redirected:
    /// echo still belongs on the console the code is typed into.
    fn use_own_console() {
        use windows_sys::Win32::{
            Foundation::{GENERIC_READ, GENERIC_WRITE},
            Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING},
            System::Console::{SetStdHandle, STD_OUTPUT_HANDLE},
        };
        for (name, slot) in [
            (windows_sys::w!("CONIN$"), STD_INPUT_HANDLE),
            (windows_sys::w!("NUL"), STD_OUTPUT_HANDLE),
        ] {
            let handle = unsafe {
                CreateFileW(
                    name,
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            assert_ne!(handle, INVALID_HANDLE_VALUE);
            assert_ne!(unsafe { SetStdHandle(slot, handle) }, 0);
        }
    }

    /// Runs only inside the fresh console created by the test below.
    #[test]
    fn console_code_prompt_helper() {
        let Some(finished) = std::env::var_os(CONSOLE_CODE_TEST) else {
            return;
        };
        use_own_console();
        let console = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let mut terminal = Terminal::capture(None).unwrap();
        terminal.begin_code().unwrap();
        inject_keys(console, "ab\u{1b}cd-0e\u{8}E fgh\r");
        // Everything was queued before this read, so one read must take the whole paste.
        let code = terminal
            .poll_code()
            .unwrap()
            .expect("one read did not take the whole queued paste");
        assert_eq!(code.as_bytes(), b"ABCDEFGH");
        assert!(console_text().contains("ABCD-EFGH"));
        let mut mode = 0;
        assert_ne!(unsafe { GetConsoleMode(console, &mut mode) }, 0);
        assert_eq!(mode, terminal.normal_mode);
        terminal.begin_code().unwrap();
        inject_keys(console, "AB\u{1a}");
        let deadline = Instant::now() + Duration::from_secs(5);
        let cancelled = loop {
            match terminal.poll_code() {
                Ok(None) => {}
                Ok(Some(_)) => panic!("a cancelled console prompt submitted a code"),
                Err(error) => break error,
            }
            assert!(
                Instant::now() < deadline,
                "Control-Z did not cancel the prompt"
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(cancelled.kind(), io::ErrorKind::Interrupted);
        assert!(!terminal.alive);
        std::fs::write(finished, b"finished").unwrap();
    }

    #[test]
    fn code_prompt_echoes_the_grouped_code_in_a_real_console() {
        use std::os::windows::process::CommandExt;
        let finished =
            std::env::temp_dir().join(format!("rdx-console-code-test-{}.done", std::process::id()));
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "join_terminal::tests::console_code_prompt_helper",
            ])
            .env(CONSOLE_CODE_TEST, &finished)
            .creation_flags(CREATE_NEW_CONSOLE)
            .status()
            .unwrap();
        assert!(status.success());
        // A filter that matched nothing would also exit successfully.
        assert_eq!(std::fs::read(&finished).unwrap(), b"finished");
        std::fs::remove_file(&finished).unwrap();
    }

    #[test]
    fn console_mode_is_restored_when_attached() {
        let console = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let mut original = 0;
        if console.is_null() || unsafe { GetConsoleMode(console, &mut original) } == 0 {
            eprintln!("Skipped console mode check because this test has no interactive console.");
            return;
        }
        let mut terminal = Terminal::capture(None).unwrap();
        terminal.begin_code().unwrap();
        let mut reading = 0;
        assert_ne!(unsafe { GetConsoleMode(console, &mut reading) }, 0);
        assert_eq!(reading & (ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT), 0);
        terminal.end_code();
        drop(terminal);
        let mut restored = 0;
        assert_ne!(unsafe { GetConsoleMode(console, &mut restored) }, 0);
        assert_eq!(restored, original);
    }
}

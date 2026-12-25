use super::*;
use rdx_session::lan::{ExperimentalLanHelper, ExperimentalStoreChannel};
use std::{
    ffi::CStr,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Cursor, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::OnceCell,
    task::JoinSet,
    time::timeout,
};

const STEP: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
enum Exit {
    Shutdown,
    ParentEof,
    InvalidInitialize,
}

fn fixture_root() -> PathBuf {
    let root = PathBuf::from(
        std::env::var_os("RDX_OWNER_FIXTURE_ROOT").expect("private owner fixture root required"),
    );
    assert!(root.is_absolute());
    assert!(root.canonicalize().expect("canonical fixture root") == root);
    let directory = File::open(&root).expect("existing fixture root");
    let metadata = directory.metadata().expect("fixture metadata");
    assert!(metadata.is_dir());
    assert!(metadata.uid() == unsafe { libc::geteuid() });
    assert_eq!(metadata.mode() & 0o7777, 0o700);
    assert!(fs::read_dir(&root)
        .expect("empty fixture root")
        .next()
        .is_none());
    let mut filesystem = std::mem::MaybeUninit::<libc::statfs>::uninit();
    assert_eq!(
        unsafe { libc::fstatfs(directory.as_raw_fd(), filesystem.as_mut_ptr()) },
        0
    );
    let filesystem = unsafe { filesystem.assume_init() };
    assert!(unsafe { CStr::from_ptr(filesystem.f_fstypename.as_ptr()) }.to_bytes() == b"apfs");
    assert_ne!(filesystem.f_flags & libc::MNT_LOCAL as u32, 0);
    root
}

async fn frame(socket: &mut UnixStream, maximum: usize) -> Vec<u8> {
    timeout(STEP, async {
        let mut header = [0; 4];
        socket.read_exact(&mut header).await.expect("frame header");
        let size = u32::from_be_bytes(header) as usize;
        assert!((2..=maximum).contains(&size));
        let mut bytes = vec![0; size + 4];
        bytes[..4].copy_from_slice(&header);
        socket
            .read_exact(&mut bytes[4..])
            .await
            .expect("frame body");
        bytes
    })
    .await
    .expect("frame deadline")
}

async fn command(socket: &mut UnixStream, command: &ParentCommand) {
    let mut bytes = Vec::new();
    write_parent_command(&mut bytes, command).expect("encode parent command");
    timeout(STEP, socket.write_all(&bytes))
        .await
        .expect("command deadline")
        .expect("parent command");
}

async fn eof(socket: &mut UnixStream) {
    let mut byte = [0];
    assert_eq!(
        timeout(STEP, socket.read(&mut byte))
            .await
            .expect("EOF deadline")
            .expect("socket EOF"),
        0
    );
}

/// A terminal newer than its owner probes for a discovery mode by sending a field the owner does
/// not know. The owner must end that one connection without an error frame, which is how the
/// terminal tells "not supported" from a failure, and keep serving every other terminal.
async fn undecodable_command_closes_only_its_terminal(path: &Path, first: &mut UnixStream) {
    let mut probe = timeout(STEP, UnixStream::connect(path))
        .await
        .expect("probe connect deadline")
        .expect("probe connect");
    read_terminal_event(&mut Cursor::new(
        frame(&mut probe, MAX_TERMINAL_FRAME).await,
    ))
    .expect("probe hello frame");
    let payload = br#"{"kind":"discover_start","mode":"browse","later":true}"#;
    let mut bytes = ((payload.len() + 2) as u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(&[PROTOCOL, 3]);
    bytes.extend_from_slice(payload);
    timeout(STEP, probe.write_all(&bytes))
        .await
        .expect("probe deadline")
        .expect("probe command");
    eof(&mut probe).await;
    let mut byte = [0];
    let still_open = timeout(Duration::from_millis(300), first.read(&mut byte)).await;
    assert!(still_open.is_err(), "the first terminal was closed too");
}

fn absent(path: &Path) {
    assert_eq!(
        fs::symlink_metadata(path)
            .expect_err("fixture socket removed")
            .kind(),
        std::io::ErrorKind::NotFound
    );
}

async fn check_runtime(root: &Path, exit: Exit) {
    let terminal_directory = root.join("ipc");
    let helper_directory = root.join("helper");
    for directory in [
        root,
        terminal_directory.as_path(),
        helper_directory.as_path(),
    ] {
        DirBuilder::new()
            .mode(0o700)
            .create(directory)
            .expect("new fixture directory");
    }
    let helper = Arc::new(
        timeout(
            STEP,
            ExperimentalLanHelper::open(
                helper_directory.clone(),
                ExperimentalStoreChannel::Development,
                tokio::time::Instant::now() + STEP,
            ),
        )
        .await
        .expect("helper deadline")
        .expect("disposable helper store"),
    );
    let helper_released = Arc::downgrade(&helper);
    let environment = Environment::Fixture {
        terminal_directory: terminal_directory.clone(),
        helper: Arc::new(OnceCell::new_with(Some(helper))),
    };
    let controller_path = root.join("parent.sock");
    let controller_listener = UnixListener::bind(&controller_path).expect("isolated controller");
    fs::set_permissions(&controller_path, fs::Permissions::from_mode(0o600))
        .expect("private controller socket");
    let mut controller = timeout(STEP, UnixStream::connect(&controller_path))
        .await
        .expect("controller connect deadline")
        .expect("controller connect");
    let (accepted, _) = timeout(STEP, controller_listener.accept())
        .await
        .expect("controller accept deadline")
        .expect("controller accept");
    rdx_control::same_user(&accepted).expect("same-user controller");
    let controller_io =
        crate::Controller::from_stream(accepted).expect("duplicated controller descriptors");
    let terminal_path = terminal_directory.join("client-owner.sock");
    let lock_path = terminal_directory.join("client-owner.lock");
    absent(&terminal_path);
    absent(&lock_path);
    let mut tasks = JoinSet::new();
    tasks.spawn(run_controller(
        controller_io,
        environment,
        fixture_runner(),
        DesktopRequest::default(),
    ));
    let channel = match rdx_control::CHANNEL {
        "development" => Channel::Development,
        "release" => Channel::Release,
        _ => panic!("unsupported compiled channel"),
    };
    if matches!(exit, Exit::InvalidInitialize) {
        command(&mut controller, &ParentCommand::Shutdown {}).await;
    } else {
        command(
            &mut controller,
            &ParentCommand::Initialize {
                channel,
                native_clipboard: false,
            },
        )
        .await;
        let ParentEvent::OwnerReady { owner } = read_parent_event(&mut Cursor::new(
            frame(&mut controller, MAX_PARENT_FRAME).await,
        ))
        .expect("owner ready frame") else {
            panic!("expected OwnerReady");
        };
        let metadata = fs::symlink_metadata(&terminal_path).expect("isolated terminal socket");
        assert!(metadata.file_type().is_socket());
        assert!(metadata.uid() == unsafe { libc::geteuid() });
        assert_eq!(metadata.mode() & 0o777, 0o600);
        let mut terminal = timeout(STEP, UnixStream::connect(&terminal_path))
            .await
            .expect("terminal connect deadline")
            .expect("terminal connect");
        rdx_control::same_user(&terminal).expect("same-user owner");
        let TerminalEvent::Hello { owner: hello } = read_terminal_event(&mut Cursor::new(
            frame(&mut terminal, MAX_TERMINAL_FRAME).await,
        ))
        .expect("terminal hello frame") else {
            panic!("expected Hello");
        };
        assert_eq!(hello, owner);
        undecodable_command_closes_only_its_terminal(&terminal_path, &mut terminal).await;
        match exit {
            Exit::Shutdown => {
                command(&mut controller, &ParentCommand::Shutdown {}).await;
                assert!(matches!(
                    read_parent_event(&mut Cursor::new(
                        frame(&mut controller, MAX_PARENT_FRAME).await
                    ))
                    .expect("owner closed frame"),
                    ParentEvent::OwnerClosed {}
                ));
                eof(&mut controller).await;
            }
            Exit::ParentEof => {
                timeout(STEP, controller.shutdown())
                    .await
                    .expect("parent EOF deadline")
                    .expect("parent write EOF");
                eof(&mut controller).await;
            }
            Exit::InvalidInitialize => unreachable!(),
        }
        eof(&mut terminal).await;
    }
    let result = timeout(STEP, tasks.join_next())
        .await
        .expect("owner join deadline")
        .expect("owner task")
        .expect("owner joined");
    match exit {
        Exit::InvalidInitialize => {
            assert_eq!(
                result.expect_err("Initialize required").kind(),
                std::io::ErrorKind::InvalidData
            );
            eof(&mut controller).await;
            absent(&lock_path);
        }
        Exit::Shutdown | Exit::ParentEof => {
            result.expect("orderly owner completion");
            assert!(lock_path.is_file());
        }
    }
    assert!(tasks.is_empty());
    assert!(helper_released.upgrade().is_none());
    absent(&terminal_path);
    if !matches!(exit, Exit::InvalidInitialize) {
        let reacquired = crate::acquire_in(&terminal_directory).expect("released owner lock");
        drop(reacquired);
        absent(&terminal_path);
    }
    drop(controller);
    drop(controller_listener);
    fs::remove_file(&controller_path).expect("remove fixture-owned controller socket");
    absent(&controller_path);
    assert!(fs::read_dir(&helper_directory)
        .expect("retained helper evidence")
        .next()
        .is_some());
}

#[tokio::test]
#[ignore = "isolated owner IPC proof; requires empty private APFS RDX_OWNER_FIXTURE_ROOT"]
async fn isolated_owner_runtime_uses_real_ipc_and_cleans_up() {
    timeout(Duration::from_secs(30), async {
        let root = fixture_root();
        for (directory, exit) in [
            ("s", Exit::Shutdown),
            ("e", Exit::ParentEof),
            ("i", Exit::InvalidInitialize),
        ] {
            check_runtime(&root.join(directory), exit).await;
        }
        let mut evidence = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(root.join("result.json"))
            .expect("new runtime evidence");
        evidence.write_all(b"{\"shutdown\":true,\"parent_eof\":true,\"invalid_initialize\":true,\"owner_tasks_joined\":true,\"isolated_sockets_removed\":true}\n")
            .expect("runtime evidence retained");
        println!("owner runtime isolation passed: shutdown=1 parent_eof=1 invalid_initialize=1");
    })
    .await
    .expect("owner fixture overall deadline");
}

fn fixture_runner() -> SessionRunner {
    Arc::new(|_| Box::pin(async { panic!("unexpected fixture session") }))
}

struct DisposableRoot(PathBuf);

impl DisposableRoot {
    fn new() -> Self {
        let parent = std::env::var_os("RDX_LAN_TEST_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/private/tmp"));
        let nonce = RequestId::new().expect("fixture nonce");
        let nonce = nonce.as_bytes()[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let path = parent.join(format!("rdx-owner-runtime-{nonce}"));
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .expect("private fixture directory");
        Self(path)
    }
}

impl Drop for DisposableRoot {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("remove owned fixture directory");
    }
}

#[tokio::test]
async fn invalid_bridge_initialize_takes_no_lock_or_socket() {
    let root = DisposableRoot::new();
    let terminal_path = root.0.join("client-owner.sock");
    let lock_path = root.0.join("client-owner.lock");
    absent(&terminal_path);
    absent(&lock_path);
    let environment = Environment::Fixture {
        terminal_directory: root.0.clone(),
        helper: Arc::new(OnceCell::new()),
    };
    let (controller, mut control) = crate::controller();
    let task = tokio::spawn(run_controller(
        controller,
        environment,
        fixture_runner(),
        DesktopRequest::default(),
    ));
    control
        .commands
        .send(ParentCommand::Shutdown {})
        .await
        .expect("invalid initial command");
    let result = timeout(STEP, task)
        .await
        .expect("owner join deadline")
        .expect("owner joined");
    assert_eq!(
        result.expect_err("Initialize required").kind(),
        std::io::ErrorKind::InvalidData
    );
    assert!(control.events.recv().await.is_none());
    absent(&terminal_path);
    absent(&lock_path);
}

#[tokio::test]
async fn acquired_owner_serves_channel_controller_and_releases_after_shutdown() {
    let root = DisposableRoot::new();
    let owner = crate::acquire_in(&root.0).expect("acquire owner before controller");
    assert!(crate::acquire_in(&root.0).is_err());
    let (controller, mut control) = crate::controller();
    let task = tokio::spawn(owner.serve(controller, fixture_runner(), Arc::new(OnceCell::new())));
    control
        .commands
        .send(ParentCommand::Initialize {
            channel: crate::channel().expect("compiled channel"),
            native_clipboard: false,
        })
        .await
        .expect("initialize acquired owner");
    let Some(ParentEvent::OwnerReady { owner }) = timeout(STEP, control.events.recv())
        .await
        .expect("owner ready deadline")
    else {
        panic!("expected OwnerReady");
    };
    let terminal_path = root.0.join("client-owner.sock");
    let mut terminal = UnixStream::connect(&terminal_path)
        .await
        .expect("acquired owner terminal");
    let hello = read_terminal_event(&mut Cursor::new(
        frame(&mut terminal, MAX_TERMINAL_FRAME).await,
    ))
    .expect("terminal hello");
    assert!(matches!(hello, TerminalEvent::Hello { owner: hello } if hello == owner));
    assert!(crate::acquire_in(&root.0).is_err());
    control
        .commands
        .send(ParentCommand::Shutdown {})
        .await
        .expect("shutdown acquired owner");
    assert!(matches!(
        timeout(STEP, control.events.recv())
            .await
            .expect("owner closed deadline"),
        Some(ParentEvent::OwnerClosed {})
    ));
    eof(&mut terminal).await;
    timeout(STEP, task)
        .await
        .expect("owner join deadline")
        .expect("owner joined")
        .expect("orderly acquired owner completion");
    assert!(control.events.recv().await.is_none());
    absent(&terminal_path);
    let reacquired = crate::acquire_in(&root.0).expect("released acquired owner lock");
    drop(reacquired);
    absent(&terminal_path);
}

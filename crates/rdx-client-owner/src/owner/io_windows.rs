use rdx_control::client_owner::wire::{
    self, Channel, ParentCommand, ParentEvent, TerminalCommand, TerminalEvent,
};
use rdx_control::{PipeListener, PipeStream};
use std::{
    io::{self, Cursor, Read, Write},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::Mutex,
    task::{self, JoinHandle},
};
use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
    Storage::FileSystem::{GetFileType, FILE_TYPE_PIPE},
    System::Console::{GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
};
use zeroize::Zeroizing;

const FRAME_DEADLINE: Duration = Duration::from_secs(5);
const ACCEPT_POLL: Duration = Duration::from_millis(100);

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid owner transport")
}

fn timed_out() -> io::Error {
    io::Error::from(io::ErrorKind::TimedOut)
}

fn valid_length(header: [u8; 4], maximum: usize) -> io::Result<usize> {
    let length = u32::from_be_bytes(header) as usize;
    if !(2..=maximum).contains(&length) {
        return Err(invalid());
    }
    Ok(length)
}

async fn async_frame(
    reader: &mut (impl AsyncRead + Unpin),
    maximum: usize,
) -> io::Result<Zeroizing<Vec<u8>>> {
    let mut header = [0; 4];
    reader.read_exact(&mut header[..1]).await?;
    tokio::time::timeout(FRAME_DEADLINE, async {
        reader.read_exact(&mut header[1..]).await?;
        let length = valid_length(header, maximum)?;
        let mut bytes = Zeroizing::new(vec![0; length + 4]);
        bytes[..4].copy_from_slice(&header);
        reader.read_exact(&mut bytes[4..]).await?;
        Ok(bytes)
    })
    .await
    .map_err(|_| timed_out())?
}

async fn async_send(writer: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> io::Result<()> {
    tokio::time::timeout(FRAME_DEADLINE, async {
        writer.write_all(bytes).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| timed_out())?
}

fn read_initial_byte(reader: &mut impl Read, header: &mut [u8; 4]) -> io::Result<bool> {
    match reader.read_exact(&mut header[..1]) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(false),
        Err(error) => Err(error),
    }
}

fn pipe_frame(stream: &mut PipeStream, maximum: usize) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
    let mut header = [0; 4];
    if !read_initial_byte(stream, &mut header)? {
        return Ok(None);
    }
    stream.set_read_deadline(Some(Instant::now() + FRAME_DEADLINE));
    let result = (|| {
        stream.read_exact(&mut header[1..])?;
        let length = valid_length(header, maximum)?;
        let mut bytes = Zeroizing::new(vec![0; length + 4]);
        bytes[..4].copy_from_slice(&header);
        stream.read_exact(&mut bytes[4..])?;
        Ok(bytes)
    })();
    stream.set_read_deadline(None);
    result.map(Some)
}

async fn receive_pipe(
    slot: &mut Option<PipeStream>,
    maximum: usize,
) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
    let mut stream = slot.take().ok_or_else(invalid)?;
    let (returned, result) = task::spawn_blocking(move || {
        let result = pipe_frame(&mut stream, maximum);
        (stream, result)
    })
    .await
    .map_err(io::Error::other)?;
    *slot = Some(returned);
    result
}

async fn send_pipe(slot: &mut Option<PipeStream>, bytes: Zeroizing<Vec<u8>>) -> io::Result<()> {
    let mut stream = slot.take().ok_or_else(invalid)?;
    let (returned, result) = task::spawn_blocking(move || {
        stream.set_write_deadline(Some(Instant::now() + FRAME_DEADLINE));
        let result = stream.write_all(&bytes);
        stream.set_write_deadline(None);
        (stream, result)
    })
    .await
    .map_err(io::Error::other)?;
    *slot = Some(returned);
    result
}

fn inherited_pipe(which: u32) -> io::Result<()> {
    let handle = unsafe { GetStdHandle(which) };
    if handle.is_null()
        || handle == INVALID_HANDLE_VALUE
        || unsafe { GetFileType(handle) } != FILE_TYPE_PIPE
    {
        return Err(invalid());
    }
    Ok(())
}

pub struct Controller(ControllerReader, ControllerWriter);
pub struct ControllerReader(tokio::io::Stdin);
pub struct ControllerWriter(tokio::io::Stdout);

impl Controller {
    pub fn inherited() -> io::Result<Self> {
        inherited_pipe(STD_INPUT_HANDLE)?;
        inherited_pipe(STD_OUTPUT_HANDLE)?;
        Ok(Self(
            ControllerReader(tokio::io::stdin()),
            ControllerWriter(tokio::io::stdout()),
        ))
    }

    pub fn into_split(self) -> (ControllerReader, ControllerWriter) {
        (self.0, self.1)
    }
}

impl ControllerReader {
    pub async fn recv(&mut self) -> io::Result<ParentCommand> {
        let bytes = async_frame(&mut self.0, wire::MAX_PARENT_FRAME).await?;
        wire::read_parent_command(&mut Cursor::new(bytes.as_slice()))
    }
}

impl ControllerWriter {
    pub async fn send(&mut self, message: &ParentEvent) -> io::Result<()> {
        let mut bytes = Zeroizing::new(Vec::new());
        wire::write_parent_event(&mut *bytes, message)?;
        async_send(&mut self.0, &bytes).await
    }
}

pub struct Listener {
    socket: Arc<PipeListener>,
    pending: Mutex<Option<JoinHandle<io::Result<PipeStream>>>>,
}

impl Listener {
    pub fn acquire(channel: Channel) -> io::Result<Self> {
        if channel.as_str() != rdx_control::CHANNEL {
            return Err(invalid());
        }
        Ok(Self {
            socket: Arc::new(PipeListener::bind_viewer_owner()?),
            pending: Mutex::new(None),
        })
    }

    pub async fn accept(&self) -> io::Result<Terminal> {
        loop {
            let mut pending = self.pending.lock().await;
            let worker = pending.get_or_insert_with(|| {
                let socket = self.socket.clone();
                task::spawn_blocking(move || socket.accept(Instant::now() + ACCEPT_POLL))
            });
            let result = worker.await.map_err(io::Error::other)?;
            *pending = None;
            match result {
                Ok(stream) => {
                    let writer = stream.try_clone()?;
                    return Ok(Terminal(stream, writer));
                }
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                    drop(pending);
                    task::yield_now().await;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

pub struct Terminal(PipeStream, PipeStream);
pub struct TerminalReader(Option<PipeStream>);
pub struct TerminalWriter(Option<PipeStream>);

impl Terminal {
    pub fn into_split(self) -> (TerminalReader, TerminalWriter) {
        (TerminalReader(Some(self.0)), TerminalWriter(Some(self.1)))
    }
}

impl TerminalReader {
    pub async fn recv(&mut self) -> io::Result<Option<TerminalCommand>> {
        let Some(bytes) = receive_pipe(&mut self.0, wire::MAX_TERMINAL_FRAME).await? else {
            return Ok(None);
        };
        wire::read_terminal_command(&mut Cursor::new(bytes.as_slice())).map(Some)
    }
}

impl TerminalWriter {
    pub async fn send(&mut self, message: &TerminalEvent) -> io::Result<()> {
        let mut bytes = Zeroizing::new(Vec::new());
        wire::write_terminal_event(&mut *bytes, message)?;
        send_pipe(&mut self.0, bytes).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TimedOutReader;

    impl Read for TimedOutReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::TimedOut.into())
        }
    }

    #[test]
    fn first_byte_timeout_means_idle_frame() {
        let mut header = [0; 4];
        assert!(!read_initial_byte(&mut TimedOutReader, &mut header).unwrap());
    }

    #[test]
    fn eof_before_first_byte_is_not_idle() {
        let mut header = [0; 4];
        assert_eq!(
            read_initial_byte(&mut Cursor::new([]), &mut header)
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn oversized_header_is_rejected_before_body() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        tx.write_all(&65u32.to_be_bytes()).await.unwrap();
        assert_eq!(
            async_frame(&mut rx, 64).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[tokio::test(start_paused = true)]
    async fn partial_frame_expires_once_after_first_byte() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        let reading = tokio::spawn(async move { async_frame(&mut rx, 64).await });
        tokio::time::advance(Duration::from_secs(20)).await;
        assert!(!reading.is_finished());
        tx.write_all(&[0]).await.unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(4)).await;
        tx.write_all(&[0]).await.unwrap();
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(
            reading.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Windows is required");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    use rdx_host::windows_capture::WindowsCaptureFrames;
    use rdx_win_desktop::DesktopError;
    use std::time::{Duration, Instant};

    let headless = std::env::args().any(|argument| argument == "--probe-headless");
    let mut source = match WindowsCaptureFrames::start(30) {
        Ok(source) if !headless => source,
        Ok(mut source) => {
            let _ = source.stop();
            panic!("session 0 unexpectedly opened the interactive desktop");
        }
        Err(DesktopError::Unavailable) if headless => {
            println!("headless Windows media frame unavailable");
            return;
        }
        Err(error) => panic!("could not start Windows capture: {error}"),
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut first = None;
    while Instant::now() < deadline {
        match source.next(Duration::from_millis(200)) {
            Ok(Some(frame)) => {
                assert_eq!(
                    frame.bytes.len(),
                    frame.stride as usize * frame.height as usize
                );
                assert_eq!(frame.stride, frame.width * 4);
                first = Some((frame.width, frame.height, frame.timestamp_us));
                break;
            }
            Ok(None) => (),
            Err(error) => panic!("Windows capture ended before a frame: {error}"),
        }
    }
    source.stop().expect("Windows capture worker did not join");
    let (width, height, timestamp_us) = first.expect("no Windows media frame within five seconds");
    println!("windows media frame accepted: {width}x{height}, timestamp_us={timestamp_us}");
}

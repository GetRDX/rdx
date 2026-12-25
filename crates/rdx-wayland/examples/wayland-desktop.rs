//! Runs the desktop thread on this session's compositor for a few seconds: opens a link,
//! counts the frames it delivers and prints the grant and the timings. A development check.

#[cfg(target_os = "linux")]
fn main() {
    use std::time::{Duration, Instant};
    let desktop = match rdx_wayland::Desktop::start() {
        Ok(desktop) => desktop,
        Err(error) => {
            eprintln!("start failed: {error}");
            std::process::exit(1);
        }
    };
    let handle = desktop.handle();
    handle.channel_changed(true);
    let started = Instant::now();
    let mut frames = 0u32;
    let mut first = None;
    let mut grant = false;
    while started.elapsed() < Duration::from_secs(5) {
        grant |= handle.take_grant().is_some();
        match handle.take_frame() {
            Ok(Some(frame)) => {
                frames += 1;
                first.get_or_insert((started.elapsed(), frame.width, frame.height));
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("frame failed: {error}");
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    println!(
        "phase {:?} grant {grant} frames {frames} first {first:?}",
        handle.phase()
    );
    handle.channel_changed(false);
    handle.stop();
    match desktop.finish() {
        Ok(report) => println!("finished clean {}", report.is_clean()),
        Err(error) => println!("finish failed: {error}"),
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {}

//! Says what this account's Wayland compositor offers a Linux host, captures one picture with
//! and one without the pointer, and moves the pointer to the display's centre and back to a
//! corner. It types nothing and clicks nothing.

#[cfg(target_os = "linux")]
fn main() {
    let mut client = match rdx_wayland::Client::connect() {
        Ok(client) => client,
        Err(error) => {
            println!("connect: {error}");
            std::process::exit(1);
        }
    };
    let report = client.probe();
    for (interface, version) in &report.globals {
        println!("global {interface} v{version}");
    }
    println!("outputs {:?}", report.outputs);
    println!(
        "screencopy={} virtual_pointer={} virtual_keyboard={} seat_keymap={}",
        report.has_screencopy,
        report.has_virtual_pointer,
        report.has_virtual_keyboard,
        report.seat_keymap
    );
    match client.choose_output() {
        Ok(output) => println!("chosen {output:?}"),
        Err(error) => {
            println!("choose_output: {error}");
            std::process::exit(1);
        }
    }
    for with_cursor in [false, true] {
        let started = std::time::Instant::now();
        let mut result = client.request_frame(with_cursor).map(|()| None);
        while matches!(result, Ok(None)) && started.elapsed() < std::time::Duration::from_secs(3) {
            result = client
                .dispatch(std::time::Duration::from_millis(50))
                .and_then(|()| client.take_frame());
        }
        match result {
            Ok(Some(frame)) => {
                let sum: u64 = frame.bgra.iter().map(|byte| u64::from(*byte)).sum();
                println!(
                    "frame cursor={with_cursor} {}x{} bytes={} mean={} in {:?}",
                    frame.width,
                    frame.height,
                    frame.bgra.len(),
                    sum / frame.bgra.len().max(1) as u64,
                    started.elapsed()
                );
            }
            Ok(None) => println!("frame cursor={with_cursor}: timed out"),
            Err(error) => println!("frame cursor={with_cursor}: {error}"),
        }
    }
    match client.open_input() {
        Ok(()) => {
            let moved = client
                .move_to(32768, 32768)
                .and_then(|()| client.dispatch(std::time::Duration::from_millis(100)))
                .and_then(|()| client.move_to(0, 0));
            println!("pointer moves: {moved:?}");
            client.close_input();
            println!("input closed");
        }
        Err(error) => println!("open_input: {error}"),
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    println!("Linux only");
}

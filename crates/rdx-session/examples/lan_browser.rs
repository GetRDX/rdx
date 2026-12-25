#[cfg(all(feature = "experimental-lan", target_os = "linux"))]
fn main() -> std::io::Result<()> {
    use rdx_session::lan::discovery::Browser;
    use std::io::Write;
    use std::time::{Duration, Instant};

    if std::env::args_os().len() != 1 {
        eprintln!("Usage: lan_browser (stdin commands: snapshot, stop)");
        std::process::exit(2);
    }
    let started = Instant::now();
    let browser = Browser::start()?;
    let mut previous = None;
    let mut command = Vec::new();
    let mut force = true;
    loop {
        let snapshot = browser.snapshot();
        let current = (snapshot.partial, snapshot.records);
        if force || previous.as_ref() != Some(&current) {
            let records: Vec<_> = current
                .1
                .iter()
                .map(|record| {
                    serde_json::json!({
                        "id": record.id,
                        "generation": record.generation,
                        "name": record.name,
                        "routes": record.routes,
                        "key_hint": record.key_hint,
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::json!({
                    "schema_version": 1,
                    "event": "snapshot",
                    "elapsed_ms": started.elapsed().as_millis(),
                    "partial": current.0,
                    "records": records,
                })
            );
            std::io::stdout().flush()?;
            previous = Some(current);
            force = false;
        }
        if started.elapsed() >= Duration::from_secs(180) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "browser probe exceeded its lifetime",
            ));
        }
        let mut descriptor = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut descriptor, 1, 100) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            continue;
        }
        let mut byte = [0];
        let count = unsafe { libc::read(libc::STDIN_FILENO, byte.as_mut_ptr().cast(), 1) };
        if count < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if count == 0 {
            break;
        }
        if byte[0] != b'\n' {
            if command.len() >= 16 {
                return Err(std::io::Error::other("probe command is too long"));
            }
            command.push(byte[0]);
            continue;
        }
        match command.as_slice() {
            b"stop" => break,
            b"snapshot" => force = true,
            _ => return Err(std::io::Error::other("unknown probe command")),
        }
        command.clear();
    }
    let stopping = Instant::now();
    drop(browser);
    println!(
        "{}",
        serde_json::json!({
            "schema_version": 1,
            "event": "stopped",
            "drop_ms": stopping.elapsed().as_millis(),
        })
    );
    std::io::stdout().flush()
}

#[cfg(not(all(feature = "experimental-lan", target_os = "linux")))]
fn main() {
    eprintln!("This probe requires Linux and the experimental-lan feature.");
    std::process::exit(1);
}

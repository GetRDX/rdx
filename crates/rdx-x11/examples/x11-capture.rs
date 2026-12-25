#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    if let Some(result) = rdx_x11::dispatch_worker() {
        return result;
    }
    use rdx_x11::{CaptureEvent, CaptureOptions, X11Capture};
    use serde_json::json;
    use std::{
        fs,
        io::{self, BufRead, Write},
        path::PathBuf,
        time::{Duration, Instant},
    };

    fn emit(value: serde_json::Value) {
        println!("{value}");
        io::stdout().flush().unwrap();
    }

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 1 {
        return std::process::ExitCode::from(2);
    }
    let directory = PathBuf::from(&args[0]);
    if fs::create_dir(&directory).is_err() {
        return std::process::ExitCode::from(2);
    }
    let mut capture = match X11Capture::start(CaptureOptions::default()) {
        Ok(capture) => capture,
        Err(error) => {
            emit(json!({"event":"start_failed","error":error as u8}));
            return std::process::ExitCode::FAILURE;
        }
    };
    emit(json!({"event":"started","child_pid":capture.child_id()}));
    let mut frame_number = 0;
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else {
            break;
        };
        match line.as_str() {
            "poll" | "frame" => {
                let start = Instant::now();
                loop {
                    match capture.poll() {
                        CaptureEvent::Pending
                            if line == "frame" && start.elapsed() < Duration::from_secs(4) =>
                        {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        CaptureEvent::Pending => {
                            emit(json!({"event":"pending"}));
                            break;
                        }
                        CaptureEvent::Invalidated => {
                            emit(json!({"event":"invalidated"}));
                            break;
                        }
                        CaptureEvent::CleanupUncertain => {
                            emit(json!({"event":"cleanup_uncertain","reaped":false}));
                            break;
                        }
                        CaptureEvent::Finished(outcome) => {
                            emit(
                                json!({"event":"finished","outcome":format!("{outcome:?}"),"reaped":capture.is_reaped()}),
                            );
                            break;
                        }
                        CaptureEvent::Frame(frame) => {
                            let name = format!("frame-{frame_number}.bgra");
                            if fs::write(directory.join(&name), frame.pixels()).is_err() {
                                emit(json!({"event":"evidence_failed"}));
                                return std::process::ExitCode::FAILURE;
                            }
                            frame_number += 1;
                            let geometry = frame.geometry();
                            let (width, height) = geometry.dimensions();
                            let (x, y) = geometry.origin();
                            let (root_width, root_height) = geometry.root_dimensions();
                            emit(
                                json!({"event":"frame","file":name,"width":width,"height":height,
                                "x":x,"y":y,"root_width":root_width,"root_height":root_height,
                                "output":geometry.output(),"crtc":geometry.crtc(),"rotation":geometry.rotation(),
                                "stride":geometry.stride(),"timestamp_us":frame.timestamp_us(),
                                "generation":frame.generation(),"bytes":frame.pixels().len()}),
                            );
                            break;
                        }
                    }
                }
            }
            "stop" => {
                let start = Instant::now();
                let outcome = capture.close(Duration::from_millis(3500));
                emit(json!({"event":"stopped","outcome":format!("{outcome:?}"),
                    "reaped":capture.is_reaped(),"elapsed_us":start.elapsed().as_micros()}));
            }
            "drop" => {
                let start = Instant::now();
                emit(json!({"event":"dropping","child_pid":capture.child_id()}));
                drop(capture);
                emit(json!({"event":"dropped","elapsed_us":start.elapsed().as_micros()}));
                return std::process::ExitCode::SUCCESS;
            }
            _ => {
                emit(json!({"event":"invalid_command"}));
                return std::process::ExitCode::from(2);
            }
        }
    }
    let outcome = capture.close(Duration::from_millis(3500));
    emit(json!({"event":"closed","outcome":format!("{outcome:?}"),"reaped":capture.is_reaped()}));
    if capture.is_reaped() {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("this verification example requires Linux X11");
    std::process::exit(2);
}

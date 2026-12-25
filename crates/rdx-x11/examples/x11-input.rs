#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    if let Some(result) = rdx_x11::dispatch_worker() {
        return result;
    }
    use rdx_input::{Controller, Grant, ReceiveOutcome, SessionEpoch};
    use rdx_x11::{
        input_time, CaptureEvent, CaptureOptions, X11Capture, X11Guard, X11Input, X11Sink,
    };
    use serde_json::{json, Value};
    use std::{
        fs,
        io::{self, BufRead, Write},
        path::PathBuf,
        time::{Duration, Instant},
    };
    fn emit(value: Value) {
        println!("{value}");
        io::stdout().flush().unwrap();
    }
    fn grant(value: Option<Grant>) -> Value {
        value.map_or(
            Value::Null,
            |g| json!({"epoch":g.epoch.get(),"token":g.token.get()}),
        )
    }
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 1 || fs::create_dir(PathBuf::from(&args[0])).is_err() {
        return std::process::ExitCode::from(2);
    }
    let mut capture = match X11Capture::start(CaptureOptions::default()) {
        Ok(capture) => capture,
        Err(error) => {
            emit(json!({"event":"start_failed","error":error as u8}));
            return std::process::ExitCode::FAILURE;
        }
    };
    let start = Instant::now();
    let frame = loop {
        match capture.poll() {
            CaptureEvent::Frame(frame) => break frame,
            CaptureEvent::Pending if start.elapsed() < Duration::from_secs(4) => {
                std::thread::sleep(Duration::from_millis(1))
            }
            _ => {
                emit(json!({"event":"capture_failed"}));
                return std::process::ExitCode::FAILURE;
            }
        }
    };
    emit(
        json!({"event":"capture_ready","capture_pid":capture.child_id(),"generation":frame.generation(),"geometry":frame.geometry()}),
    );
    let mut sink: Option<X11Sink> = None;
    let mut guard: Option<X11Guard> = None;
    let mut controller: Option<Controller<X11Sink>> = None;
    for line in io::stdin().lock().lines() {
        let command: Value = match line.ok().and_then(|line| serde_json::from_str(&line).ok()) {
            Some(command) => command,
            None => break,
        };
        match command.get("op").and_then(Value::as_str) {
            Some("start_input") if guard.is_none() => {
                match capture
                    .input_binding(&frame)
                    .map_err(|_| rdx_x11::InputError::Invalidated)
                    .and_then(X11Input::start)
                {
                    Ok((new_sink, new_guard)) => {
                        emit(
                            json!({"event":"input_started","input_pid":new_guard.child_id(),"capture_pid":capture.child_id()}),
                        );
                        sink = Some(new_sink);
                        guard = Some(new_guard);
                    }
                    Err(error) => emit(json!({"event":"input_start_failed","error":error})),
                }
            }
            Some("initialize") if controller.is_none() && guard.is_some() => {
                match guard.as_mut().unwrap().initialize() {
                    Ok(capabilities) => {
                        let mut new_controller =
                            Controller::new(SessionEpoch::new(1).unwrap(), sink.take().unwrap());
                        let now = input_time().unwrap();
                        let initial = new_controller.tick(now).unwrap();
                        controller = Some(new_controller);
                        emit(
                            json!({"event":"ready","capabilities":capabilities,"grant":grant(initial),"time_us":now.as_micros(),"accepted_deadline_us":guard.as_ref().unwrap().accepted_deadline_us()}),
                        );
                    }
                    Err(error) => emit(
                        json!({"event":"initialize_failed","error":error,"cleanup":guard.as_ref().unwrap().status()}),
                    ),
                }
            }
            Some("packet") if controller.is_some() => {
                let bytes: Option<Vec<u8>> = command
                    .get("bytes")
                    .and_then(Value::as_array)
                    .and_then(|items| {
                        items
                            .iter()
                            .map(|item| item.as_u64().and_then(|n| u8::try_from(n).ok()))
                            .collect()
                    });
                let Some(bytes) = bytes else {
                    emit(json!({"event":"invalid_command"}));
                    continue;
                };
                let now = input_time().unwrap();
                let result = controller.as_mut().unwrap().receive(&bytes, now);
                let (outcome, error) = match result {
                    Ok(ReceiveOutcome::Applied) => ("applied", None),
                    Ok(ReceiveOutcome::Ignored) => ("ignored", None),
                    Err(error) => ("error", Some(format!("{error:?}"))),
                };
                emit(
                    json!({"event":"packet","result":outcome,"error":error,"time_us":now.as_micros(),"accepted_deadline_us":guard.as_ref().unwrap().accepted_deadline_us(),"cleanup_uncertain":controller.as_ref().unwrap().cleanup_uncertain()}),
                );
            }
            Some("tick") if controller.is_some() => {
                let now = input_time().unwrap();
                match controller.as_mut().unwrap().tick(now) {
                    Ok(value) => emit(
                        json!({"event":"tick","result":"ok","grant":grant(value),"time_us":now.as_micros(),"accepted_deadline_us":guard.as_ref().unwrap().accepted_deadline_us()}),
                    ),
                    Err(error) => emit(
                        json!({"event":"tick","result":"error","error":format!("{error:?}"),"time_us":now.as_micros()}),
                    ),
                }
            }
            Some("guard") if guard.is_some() => {
                let guard = guard.as_mut().unwrap();
                let result = guard.check();
                emit(
                    json!({"event":"guard","result":if result.is_ok(){"ok"}else{"error"},"phase":result.as_ref().ok(),"error":result.err(),"cleanup":guard.status(),"accepted_deadline_us":guard.accepted_deadline_us()}),
                );
            }
            Some("capture_stop") => {
                capture.request_stop();
                emit(json!({"event":"capture_stopped"}));
            }
            Some("drop") => {
                emit(
                    json!({"event":"dropping","input_pid":guard.as_ref().map(X11Guard::child_id),"capture_pid":capture.child_id()}),
                );
                drop(controller);
                drop(sink);
                drop(guard);
                drop(capture);
                emit(json!({"event":"dropped"}));
                return std::process::ExitCode::SUCCESS;
            }
            Some("close") => break,
            _ => emit(json!({"event":"invalid_command"})),
        }
    }
    let controller_result = controller
        .as_mut()
        .map(|controller| controller.close().map_err(|error| format!("{error:?}")));
    drop(controller);
    drop(sink);
    let cleanup = guard.as_mut().map(X11Guard::finish);
    let capture_outcome = capture.close(Duration::from_millis(3500));
    emit(
        json!({"event":"closed","controller_result":controller_result,"cleanup":cleanup,"capture_outcome":format!("{capture_outcome:?}"),"capture_reaped":capture.is_reaped()}),
    );
    if cleanup.is_none_or(|value| value.reaped) && capture.is_reaped() {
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

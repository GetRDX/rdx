#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use rdx_input::Button;
    use rdx_x11::{ButtonSet, CaptureOptions, Desktop, DesktopHandle, InPlace};
    use serde_json::{json, Value};
    use std::{
        io::{self, BufRead, Write},
        time::{Duration, Instant},
    };

    if let Some(result) = rdx_x11::dispatch_worker() {
        return result;
    }
    if std::env::args_os().len() != 1 {
        return std::process::ExitCode::from(2);
    }

    fn emit(value: Value) {
        println!("{value}");
        io::stdout().flush().unwrap();
    }

    fn wait_grant(handle: &DesktopHandle) -> Result<[u8; 24], &'static str> {
        let start = Instant::now();
        loop {
            if let Some(grant) = handle.take_grant() {
                return Ok(grant);
            }
            if handle.failure().is_some() {
                return Err("desktop_failed");
            }
            if start.elapsed() >= Duration::from_secs(6) {
                return Err("grant_timeout");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn packet(grant: &[u8; 24], sequence: u64, kind: u8, body: &[u8]) -> Vec<u8> {
        let mut packet = Vec::with_capacity(30 + body.len());
        packet.extend_from_slice(b"RDXI\x01");
        packet.push(kind);
        packet.extend_from_slice(&grant[6..22]);
        packet.extend_from_slice(&sequence.to_be_bytes());
        packet.extend_from_slice(body);
        packet
    }

    fn point(command: &Value) -> Option<[u8; 4]> {
        let x = u16::try_from(command.get("x")?.as_u64()?).ok()?;
        let y = u16::try_from(command.get("y")?.as_u64()?).ok()?;
        let mut body = [0; 4];
        body[..2].copy_from_slice(&x.to_be_bytes());
        body[2..].copy_from_slice(&y.to_be_bytes());
        Some(body)
    }

    fn axis(command: &Value, name: &str) -> Option<i16> {
        i16::try_from(command.get(name)?.as_i64()?).ok()
    }

    fn buttons(command: &Value) -> Option<ButtonSet> {
        command
            .get("buttons")?
            .as_array()?
            .iter()
            .try_fold(ButtonSet::EMPTY, |set, name| {
                Some(set.with(match name.as_str()? {
                    "primary" => Button::Primary,
                    "secondary" => Button::Secondary,
                    "middle" => Button::Middle,
                    _ => return None,
                }))
            })
    }

    fn in_place(operation: &str, command: &Value) -> Result<InPlace, &'static str> {
        match operation {
            "move_by" => Ok(InPlace::MoveBy {
                dx: axis(command, "dx").ok_or("invalid_movement")?,
                dy: axis(command, "dy").ok_or("invalid_movement")?,
            }),
            "hold" => buttons(command)
                .map(InPlace::Buttons)
                .ok_or("invalid_buttons"),
            "scroll_here" => Ok(InPlace::Wheel {
                horizontal: axis(command, "horizontal").ok_or("invalid_wheel")?,
                vertical: axis(command, "vertical").ok_or("invalid_wheel")?,
            }),
            _ => Err("invalid_command"),
        }
    }

    let desktop = match Desktop::start(CaptureOptions::default()) {
        Ok(desktop) => desktop,
        Err(error) => {
            emit(json!({"event":"start_failed","error":error.to_string()}));
            return std::process::ExitCode::FAILURE;
        }
    };
    let handle = desktop.handle();
    let mut grant: Option<[u8; 24]> = None;
    let mut sequence = 0_u64;
    let mut last_epoch = 0_u64;
    emit(json!({"event":"started","phase":"waiting"}));

    for line in io::stdin().lock().lines() {
        let command: Value = match line.ok().and_then(|line| serde_json::from_str(&line).ok()) {
            Some(command) => command,
            None => break,
        };
        let operation = command.get("op").and_then(Value::as_str);
        let result: Result<Value, &'static str> = match operation {
            Some("connect") => {
                handle.channel_changed(true);
                wait_grant(&handle).and_then(|new_grant| {
                    let epoch = u64::from_be_bytes(new_grant[6..14].try_into().unwrap());
                    if last_epoch != 0 && epoch <= last_epoch {
                        return Err("epoch_not_increased");
                    }
                    let increased = epoch > last_epoch;
                    last_epoch = epoch;
                    sequence = 0;
                    grant = Some(new_grant);
                    Ok(json!({"event":"ready","epoch":epoch,"increased":increased,"phase":format!("{:?}",handle.phase())}))
                })
            }
            Some("disconnect") => {
                handle.channel_changed(false);
                grant = None;
                sequence = 0;
                let cleared =
                    handle.take_grant().is_none() && matches!(handle.take_frame(), Ok(None));
                Ok(
                    json!({"event":"disconnected","phase":format!("{:?}",handle.phase()),"cleared":cleared}),
                )
            }
            Some("renew") => wait_grant(&handle).map(|new_grant| {
                let epoch = u64::from_be_bytes(new_grant[6..14].try_into().unwrap());
                let token_changed = grant
                    .as_ref()
                    .is_some_and(|previous| previous[14..22] != new_grant[14..22]);
                if epoch != last_epoch {
                    sequence = 0;
                    last_epoch = epoch;
                }
                grant = Some(new_grant);
                json!({"event":"renewed","epoch":epoch,"token_changed":token_changed})
            }),
            Some(operation @ ("reset" | "heartbeat" | "move" | "button")) => {
                let current = grant.as_ref().ok_or("no_grant");
                current.and_then(|current| {
                    let (kind, body) = match operation {
                        "reset" => (1, Vec::new()),
                        "heartbeat" => (2, Vec::new()),
                        "move" => (4, point(&command).ok_or("invalid_point")?.to_vec()),
                        "button" => {
                            let edge = match command.get("edge").and_then(Value::as_str) {
                                Some("up") => 0,
                                Some("down") => 1,
                                _ => return Err("invalid_edge"),
                            };
                            let mut body = vec![0, edge];
                            body.extend_from_slice(&point(&command).ok_or("invalid_point")?);
                            (5, body)
                        }
                        _ => unreachable!(),
                    };
                    sequence = sequence.checked_add(1).ok_or("sequence_exhausted")?;
                    handle
                        .enqueue(&packet(current, sequence, kind, &body))
                        .map_err(|_| "enqueue_failed")?;
                    Ok(json!({"event":"queued","op":operation,"sequence":sequence}))
                })
            }
            Some(operation @ ("move_by" | "hold" | "scroll_here")) => in_place(operation, &command)
                .and_then(|action| {
                    handle
                        .enqueue_in_place(action)
                        .map_err(|_| "enqueue_failed")?;
                    Ok(json!({"event":"queued","op":operation}))
                }),
            Some("frame") => {
                let start = Instant::now();
                loop {
                    match handle.take_frame() {
                        Ok(Some(frame)) => {
                            let (width, height) = frame.geometry().dimensions();
                            break Ok(
                                json!({"event":"frame","width":width,"height":height,"timestamp_us":frame.timestamp_us(),"bytes":frame.pixels().len()}),
                            );
                        }
                        Ok(None) if start.elapsed() < Duration::from_secs(3) => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        _ => break Err("frame_unavailable"),
                    }
                }
            }
            Some("phase") => Ok(
                json!({"event":"phase","phase":format!("{:?}",handle.phase()),"fault":handle.failure().map(|error|error.to_string())}),
            ),
            Some("close") => break,
            _ => Err("invalid_command"),
        };
        match result {
            Ok(value) => emit(value),
            Err(error) => emit(
                json!({"event":"command_failed","error":error,"phase":format!("{:?}",handle.phase())}),
            ),
        }
    }

    handle.stop();
    match desktop.finish() {
        Ok(report) => {
            let clean = report.is_clean();
            let inputs: Vec<_> = report
                .inputs
                .iter()
                .map(|input| {
                    json!({"generation":input.generation,"worker_pid":input.worker_pid,"controller_closed":input.controller_closed,"releases":input.cleanup.releases,"reaped":input.cleanup.reaped})
                })
                .collect();
            emit(
                json!({"event":"closed","clean":clean,"capture_pid":report.capture_pid,"capture_outcome":format!("{:?}",report.capture_outcome),"capture_reaped":report.capture_reaped,"inputs":inputs,"fault":report.fault.map(|error|error.to_string())}),
            );
            if clean {
                std::process::ExitCode::SUCCESS
            } else {
                std::process::ExitCode::FAILURE
            }
        }
        Err(error) => {
            emit(json!({"event":"close_failed","error":error.to_string()}));
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("this verification example requires Linux X11");
    std::process::exit(2);
}

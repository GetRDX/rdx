//! A development host that shares a two-by-two square of one colour, then optionally a
//! second, instead of a screen, so the page can be tried on any machine. It checks plans with
//! the key this build was compiled with, as `rdx host guest` does.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use rdx_guest::{ButtonPointer, Control, Motion, Picture, Pointer, Wheel};
use rdx_guest_link::{
    built_in_key, system_clock, DesktopFault, GuestService, LinkEventKind, MintRequest,
    ServiceConfig, SharedDesktop,
};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(splice), Some(page), Some(plan_path)) = (
        flag(&args, "--splice"),
        flag(&args, "--page"),
        flag(&args, "--plan"),
    ) else {
        return usage();
    };
    let Some(seconds) = flag(&args, "--seconds").map_or(Some(3600), |value| value.parse().ok())
    else {
        return usage();
    };
    let Some(first) = parse_color(&flag(&args, "--color").unwrap_or_else(|| "ff0000ff".into()))
    else {
        return usage();
    };
    let second = match flag(&args, "--second") {
        Some(color) => match parse_color(&color) {
            Some(pixel) => Some(pixel),
            None => return usage(),
        },
        None => None,
    };
    let control = if args.iter().any(|arg| arg == "--input") {
        Control::Input
    } else {
        Control::ViewOnly
    };
    let Ok(plan) = std::fs::read(&plan_path) else {
        eprintln!("{}", rdx_words::guest::PLAN_UNREADABLE);
        return ExitCode::FAILURE;
    };
    let plan_key = match built_in_key() {
        Ok(key) => key,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let squares = Squares {
        pictures: [Some(first), second].into_iter().flatten().collect(),
        shown: 0,
        began: Instant::now(),
    };
    // Squares are no one's screen, so no owner's session takes them.
    let config = ServiceConfig {
        plan_key,
        clock: system_clock(),
        owner_session: std::sync::Arc::new(|| false),
        host_name: String::new(),
    };
    let (service, events) = match GuestService::start(config, Box::new(squares)) {
        Ok(started) => started,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let request = MintRequest {
        splice: &splice,
        page: &page,
        plan: &plan,
        seconds,
        control,
        sound: false,
        mic: false,
        billing: None,
    };
    let minted = match service.mint(&request) {
        Ok(minted) => minted,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    println!("{}", minted.url.as_str());
    drop(minted);
    for event in events {
        eprintln!("{event}");
        if matches!(event.kind, LinkEventKind::Closed(_)) {
            break;
        }
    }
    service.stop();
    ExitCode::SUCCESS
}

/// The colours in turn, a quarter of a second apart, each as a two-by-two picture. It applies
/// the pointer's buttons, movement and wheel, and prints each with the buttons as their bits,
/// so the older pointer prints as it always has.
struct Squares {
    pictures: Vec<Vec<u8>>,
    shown: usize,
    began: Instant,
}

impl SharedDesktop for Squares {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        self.shown = 0;
        self.began = Instant::now();
        Ok(())
    }

    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        let due = Duration::from_millis(250) * u32::try_from(self.shown).unwrap_or(u32::MAX);
        let Some(pixel) = self.pictures.get(self.shown) else {
            return Ok(None);
        };
        if self.began.elapsed() < due {
            return Ok(None);
        }
        self.shown += 1;
        Ok(Some(Picture {
            width: 2,
            height: 2,
            rgba: pixel.repeat(4),
        }))
    }

    fn point(&mut self, pointer: Pointer, _size: (u16, u16)) -> Result<(), DesktopFault> {
        eprintln!(
            "pointer {} {} {}",
            pointer.x,
            pointer.y,
            u8::from(pointer.down)
        );
        Ok(())
    }

    fn end(&mut self) {}

    fn applies_pointer(&self) -> bool {
        true
    }

    fn pointer(&mut self, pointer: ButtonPointer, _size: (u16, u16)) -> Result<(), DesktopFault> {
        eprintln!(
            "pointer {} {} {}",
            pointer.x,
            pointer.y,
            pointer.buttons.bits()
        );
        Ok(())
    }

    fn motion(&mut self, motion: Motion) -> Result<(), DesktopFault> {
        eprintln!(
            "motion {} {} {}",
            motion.dx(),
            motion.dy(),
            motion.buttons().bits()
        );
        Ok(())
    }

    fn wheel(&mut self, wheel: Wheel) -> Result<(), DesktopFault> {
        eprintln!("wheel {} {}", wheel.dx(), wheel.dy());
        Ok(())
    }
}

fn parse_color(text: &str) -> Option<Vec<u8>> {
    if text.len() != 8 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    (0..8)
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).ok())
        .collect()
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn usage() -> ExitCode {
    eprintln!(
        "rdx-guest-host --splice ws://127.0.0.1:port --page http://127.0.0.1:port --plan plan.bin [--seconds n] [--color rrggbbaa] [--second rrggbbaa] [--input]"
    );
    ExitCode::from(2)
}

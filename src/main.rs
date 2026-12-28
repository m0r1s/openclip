//! OpenClip: a replay clipper. It records the screen in the background.
//! A hotkey saves the last N seconds to an MP4 file.
#![windows_subsystem = "windows"]

mod app;
mod dust;
mod audio;
mod capture;
mod cut;
mod discord;
mod encoder;
mod film;
mod games;
mod gfx;
mod h264;
mod icons;
mod log;
mod media;
mod motion;
mod mp4;
mod mirror;
mod only;
mod recorder;
mod ring;
mod screens;
mod settings;
mod share;
mod sound;
mod tidy;
mod toast;
mod tray;
mod ui;
mod update;

use encoder::RateControl;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

/// Test mode for measurements: `openclip --test <seconds> [options]`.
/// It records for that time, saves one clip, prints numbers and stops.
fn test_mode(args: &[String]) {
    let d = settings::Settings::default();
    let mut cfg = recorder::Config {
        fps: d.fps,
        clip_seconds: d.clip_seconds,
        rc: RateControl::Quality(d.quality),
        quality: Some(d.quality),
        height: 0,
        folder: d.folder,
        desktop_audio: true,
        mic: false,
        sound_device: String::new(),
        mic_device: String::new(),
        disk: false,
        only_game: false,
        test: true,
        probe: 0,
        trim: false,
        no_fill: false,
        no_direct: false,
        no_shader: false,
    };
    let mut seconds = 10;
    // The length of the clip. 0 = the length of the buffer.
    let mut save = 0;
    // Record from start to stop too: `--film`.
    let mut film = false;
    // The screens to record: `--screen 2`, or `--screen 2,3` to change in the middle.
    let mut screens: Vec<String> = vec![];
    // Record only this window, as with a game: `--window <number>`, or `--window <number>,<number>` to change in the middle.
    let mut windows: Vec<isize> = vec![];
    let mut i = 0;
    let num = |i: &mut usize| -> u32 {
        *i += 1;
        args.get(*i).and_then(|s| s.parse().ok()).expect("number expected")
    };
    while i < args.len() {
        match args[i].as_str() {
            "--test" => seconds = num(&mut i),
            "--fps" => cfg.fps = num(&mut i),
            "--height" => cfg.height = num(&mut i),
            "--no-audio" => cfg.desktop_audio = false,
            "--probe" => cfg.probe = num(&mut i),
            "--trim" => cfg.trim = true,
            "--no-fill" => cfg.no_fill = true,
            "--no-direct" => cfg.no_direct = true,
            "--no-shader" => cfg.no_shader = true,
            "--mic" => cfg.mic = true,
            "--disk" => cfg.disk = true,
            "--film" => film = true,
            "--screen" => {
                i += 1;
                screens = args[i].split(',').map(|n| format!("\\\\.\\DISPLAY{n}")).collect();
            }
            "--window" => {
                i += 1;
                windows = args[i].split(',').map(|n| n.parse().expect("number expected")).collect();
                cfg.only_game = true;
            }
            "--save" => save = num(&mut i),
            "--seconds" => cfg.clip_seconds = num(&mut i),
            "--quality" => cfg.quality = Some(num(&mut i)),
            // The next four are for encoder experiments only.
            "--cq" => {
                cfg.quality = None;
                cfg.rc = RateControl::Quality(num(&mut i));
            }
            "--vbr" => {
                cfg.quality = None;
                cfg.rc = RateControl::Vbr(num(&mut i) * 1000);
            }
            "--qmax" => {
                cfg.quality = None;
                let q = num(&mut i);
                cfg.rc = RateControl::QualityMax(q, num(&mut i) * 1000);
            }
            "--pvbr" => {
                cfg.quality = None;
                let mean = num(&mut i) * 1000;
                cfg.rc = RateControl::PeakVbr(mean, num(&mut i) * 1000);
            }
            "--folder" => {
                i += 1;
                cfg.folder = PathBuf::from(&args[i]);
            }
            other => {
                eprintln!("unknown option {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let probe = cfg.probe;
    let save = if save == 0 { cfg.clip_seconds } else { save };
    let shared = recorder::Shared::new();
    shared.film.store(film, Ordering::Relaxed);
    shared.window.store(windows.first().copied().unwrap_or(0), Ordering::Relaxed);
    let s2 = shared.clone();
    *shared.screen.lock().unwrap() = screens.first().cloned().unwrap_or_default();
    let rec = std::thread::spawn(move || recorder::run(cfg, s2));
    let parts = screens.len().max(windows.len()).max(1);
    let part = std::time::Duration::from_secs(seconds as u64) / parts as u32;
    std::thread::sleep(part);
    for i in 1..parts {
        if let Some(w) = windows.get(i) {
            shared.window.store(*w, Ordering::Relaxed);
        }
        if let Some(s) = screens.get(i) {
            *shared.screen.lock().unwrap() = s.clone();
            shared.screen_nr.fetch_add(1, Ordering::Relaxed);
        }
        std::thread::sleep(part);
    }
    shared.save.store(if probe == 0 { save } else { 0 }, Ordering::Relaxed);
    while probe == 0 && shared.saves_done.load(Ordering::Relaxed) == 0 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    shared.quit.store(true, Ordering::Relaxed);
    let _ = rec.join();
}

/// The moment the program started. Used to measure the start time.
pub static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
/// Test mode: print the time of each start step.
pub static STAMPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn stamp(label: &'static str) {
    log::step(label);
    if STAMPS.load(std::sync::atomic::Ordering::Relaxed) {
        if let Some(t) = START.get() {
            println!("start step {:>6.1} ms  {label}", t.elapsed().as_secs_f64() * 1000.0);
        }
    }
}

fn main() {
    let _ = START.set(std::time::Instant::now());
    let args: Vec<String> = std::env::args().skip(1).collect();
    let first = args.first().map_or("", |a| a);
    // Tests and the check of an update do not write to the log of the user.
    if !args.iter().any(|a| ["--test", "--is", "--shots"].contains(&a.as_str())) {
        log::open(match first {
            "--ui" => "window",
            "--toast" => "popup",
            "--tray" => "menu",
            "--update" => "update",
            "--cover" => "discord",
            "--tidy" => "storage",
            _ => "recorder",
        });
    }
    if args.iter().any(|a| a == "--test") {
        STAMPS.store(true, std::sync::atomic::Ordering::Relaxed);
        test_mode(&args);
    } else if args.first().map_or(false, |a| a == "--is") {
        // An update asks the new file for its version before it takes the place of the old one.
        std::process::exit((args.get(1).map_or(true, |v| v != update::VERSION)) as i32);
    } else if args.iter().any(|a| a == "--update") {
        discord::save_known();
        update::helper();
    } else if args.iter().any(|a| a == "--ui") {
        ui::run(args.iter().any(|a| a == "--updated"));
    } else if args.first().map_or(false, |a| a == "--toast") {
        toast::run(args.get(1).map_or("", |s| s), args.get(2).map(PathBuf::from));
    } else if args.first().map_or(false, |a| a == "--cover") && args.len() == 3 {
        discord::helper(&args[1], &args[2]);
    } else if args.first().map_or(false, |a| a == "--tidy") {
        tidy::run();
    } else if args.first().map_or(false, |a| a == "--tray") {
        tray::run();
    } else if args.first().map_or(false, |a| a == "--shots") && args.len() == 3 {
        // Development: draw all views to PNG files, without a window. `--shots <output> <clips>`
        ui::shots(&PathBuf::from(&args[1]), &PathBuf::from(&args[2]));
    } else {
        app::run(args.iter().any(|a| a == "--again"), args.iter().any(|a| a == "--paused"));
    }
    log::finish(std::time::Duration::from_secs(1));
}

//! Experimental macOS window/event-loop host for the ARM64 backend.
//!
//! This is deliberately gated off by default (the caller checks both
//! `POMEHLE_ARM64_EXPERIMENTAL` and `POMEHLE_ARM64_WINDOW`). It does not touch
//! the ARMv6/ARMv7 launch path.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::arm64_session::{Arm64Session, TouchPhase};
use crate::options::Options;
use crate::window::{DeviceOrientation, Event, Window};

/// Run an ARM64 app in a real SDL window. Timers advance from the monotonic
/// clock and mouse presses become real UITouch/UIEvent objects delivered
/// through the guest UIResponder chain.
pub fn run(bundle_path: &Path, options: &mut Options) -> Result<(), String> {
    // Fieldrunners and most games from this era declare a landscape-only
    // interface. Honour it before booting UIKit so that the guest's
    // `_screenDimensions`, window and touch coordinates agree.
    let (orientation, screen_size, interface_orientation) = bundle_orientation(bundle_path);
    options.initial_orientation = orientation;
    options.device_screen_size = Some(screen_size);
    options.touch_map_size = None;

    let mut session = Arm64Session::boot_app(bundle_path)?;
    session.set_screen_size(screen_size);
    session.set_status_bar_orientation(interface_orientation);
    session.run_main()?;
    let mut window = Window::new("PomeHLE ARM64 (experimental)", None, None, options, None);
    // ARM64 targets iOS 11; its guest framebuffer is already rotated to the
    // interface orientation, so mouse coordinates must not be rotated again.
    window.set_ios8_coords(true);

    let mut last_frame = Instant::now();
    let trace = std::env::var("POMEHLE_ARM64_WINDOW_TRACE").as_deref() == Ok("1");
    let game_trace = trace && std::env::var("POMEHLE_ARM64_GAME_TRACE").as_deref() == Ok("1");
    let mut last_good_frame: Option<Vec<u8>> = None;
    let mut frame_number: u64 = 0;
    loop {
        window.poll_for_events(options);

        while let Some(event) = window.pop_event() {
            match event {
                Event::Quit | Event::AppWillTerminate => return Ok(()),
                Event::TouchesDown(points) => {
                    for (_, (x, y)) in points {
                        if trace {
                            eprintln!("[arm64-window] touch down ({x},{y})");
                        }
                        session.dispatch_touch(TouchPhase::Down, (x as f64, y as f64))?;
                    }
                }
                Event::TouchesMove(points) => {
                    for (_, (x, y)) in points {
                        if trace {
                            eprintln!("[arm64-window] touch move ({x},{y})");
                        }
                        session.dispatch_touch(TouchPhase::Move, (x as f64, y as f64))?;
                    }
                }
                Event::TouchesUp(points) => {
                    for (_, (x, y)) in points {
                        if trace {
                            eprintln!("[arm64-window] touch up ({x},{y})");
                        }
                        session.dispatch_touch(TouchPhase::Up, (x as f64, y as f64))?;
                    }
                }
                _ => {}
            }
        }

        // Keep the guest timer clock tied to the wall clock; never busy-wait or
        // force updateView directly.
        session.gles.begin_frame();
        session.tick()?;
        if let Ok(dir) = std::env::var("POMEHLE_ARM64_SAVE_TEXTURES") {
            if frame_number.is_multiple_of(60) {
                let _ = std::fs::create_dir_all(&dir);
                for id in session.gles.texture_ids() {
                    let path = format!("{dir}/texture-{id}.png");
                    let _ = session.gles.save_texture_png(id, &path);
                }
            }
        }
        let trace_frame = trace && frame_number.is_multiple_of(60);
        let mut game_snapshot = None;
        let (debug_forms, debug_timers) = if trace_frame {
            (
                Some(session.debug_form_names()),
                Some(session.timer_debug()),
            )
        } else {
            (None, None)
        };
        // Gameplay diagnostics are read-only getters. In addition to the
        // 60-frame window trace, log them every 5 frames when GAME_TRACE=1 so
        // short-lived projectile/damage events remain observable in a real
        // window run.
        let debug_hud = if trace_frame || (game_trace && frame_number.is_multiple_of(5)) {
            let snapshot = session.debug_hud_state();
            if !trace_frame {
                game_snapshot = snapshot.clone();
            }
            snapshot
        } else {
            None
        };
        let gl_state = if trace_frame {
            Some(session.gles.debug_state())
        } else {
            None
        };
        let (width, height, pixels) = session.gles.framebuffer();
        let colors = {
            let mut colors = std::collections::HashSet::new();
            for pixel in pixels.as_chunks::<4>().0 {
                colors.insert((pixel[0], pixel[1], pixel[2]));
            }
            colors.len()
        };
        if let (Some(forms), Some(timers)) = (debug_forms, debug_timers) {
            let draw_diag = if std::env::var("POMEHLE_ARM64_GLES_RECENT").as_deref() == Ok("1") {
                session.gles.draw_diagnostics()
            } else {
                String::new()
            };
            eprintln!(
                "[arm64-window] frame={frame_number} fb={}x{} colors={colors} calls={} unknown={} gl_state={gl_state:?} forms={forms:?} timers={timers:?} first_draw={:?} timer={:?} hud={:?} {draw_diag}",
                width,
                height,
                session.gles.calls,
                session.gles.unknown.len(),
                session.gles.first_draw,
                session.last_timer_fire(),
                debug_hud
            );
        } else if let Some(hud) = game_snapshot {
            eprintln!("[arm64-game] frame={frame_number} {hud}");
        }
        frame_number = frame_number.wrapping_add(1);
        // Some iOS 11 apps clear the single software framebuffer on every
        // updateView and only draw on the first frame after a form change.
        // Presenting that clear would blank the window, so retain the last
        // frame that actually contained rendered pixels.
        let present_pixels: &[u8] = if colors > 1 {
            last_good_frame = Some(pixels.to_vec());
            pixels
        } else {
            last_good_frame.as_deref().unwrap_or(pixels)
        };
        window.present_arm64_frame(width as usize, height as usize, present_pixels);

        let elapsed = last_frame.elapsed();
        last_frame = Instant::now();
        if elapsed < Duration::from_millis(16) {
            std::thread::sleep(Duration::from_millis(16) - elapsed);
        }
    }
}

/// Read the app's declared interface orientation without touching the game.
pub(crate) fn bundle_orientation(bundle_path: &Path) -> (DeviceOrientation, (u32, u32), i64) {
    let mut initial = "UIInterfaceOrientationPortrait".to_string();
    let mut supported = Vec::new();
    if let Ok(plist) = plist::Value::from_file(bundle_path.join("Info.plist")) {
        if let Some(dictionary) = plist.as_dictionary() {
            if let Some(value) = dictionary
                .get("UIInterfaceOrientation")
                .and_then(plist::Value::as_string)
            {
                initial = value.to_string();
            }
            if let Some(values) = dictionary
                .get("UISupportedInterfaceOrientations")
                .and_then(plist::Value::as_array)
            {
                supported = values
                    .iter()
                    .filter_map(plist::Value::as_string)
                    .map(str::to_string)
                    .collect();
            }
        }
    }
    let landscape =
        initial.contains("Landscape") || supported.iter().any(|value| value.contains("Landscape"));
    if landscape {
        // iOS orientation constants: 3 = landscape-left, 4 = landscape-right.
        // The app's declared initial interface orientation matters: rendering
        // assumes that orientation, so reporting the wrong side rotates the
        // whole guest scene by 90 degrees even when the window is landscape.
        let interface_orientation = if initial.contains("LandscapeRight") {
            4
        } else if initial.contains("LandscapeLeft") {
            3
        } else if supported
            .iter()
            .any(|value| value.contains("LandscapeRight"))
        {
            4
        } else {
            3
        };
        // Interface orientation rotates opposite to the corresponding device
        // orientation, matching the existing 32-bit bundle logic.
        (
            DeviceOrientation::LandscapeLeft,
            (480, 320),
            interface_orientation,
        )
    } else {
        (DeviceOrientation::Portrait, (320, 480), 1)
    }
}

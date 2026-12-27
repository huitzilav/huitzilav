// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::cell::RefCell;

thread_local! {static STOP:RefCell<Option<Event>>=const{RefCell::new(None)};}

pub fn after_picture() {
    if let Some(event) = STOP.take() {
        sdl3::init()
            .unwrap()
            .event()
            .unwrap()
            .push_event(event)
            .unwrap();
    }
}

#[test]
fn quit_and_close() {
    if cros_codecs::libva::Display::open().is_none() {
        eprintln!("Skipping window test because VA-API is unavailable");
        return;
    }
    let _guard = crate::capture::SDL.lock().unwrap();
    for event in [
        Event::KeyDown {
            timestamp: 0,
            window_id: 1,
            keycode: Some(Keycode::Q),
            scancode: Some(sdl3::keyboard::Scancode::Q),
            keymod: sdl3::keyboard::Mod::empty(),
            repeat: false,
            which: 0,
            raw: 0,
        },
        Event::Window {
            timestamp: 0,
            window_id: 1,
            win_event: WindowEvent::CloseRequested,
        },
    ] {
        STOP.set(Some(event));
        let result = crate::play(&Options {
            hidden: true,
            input: "tests/fixtures/sync.mkv".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(result.video.offsets.len(), 1);
    }
}

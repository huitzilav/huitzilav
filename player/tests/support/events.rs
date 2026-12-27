// SPDX-License-Identifier: MPL-2.0
use super::*;

#[test]
fn quit_and_close() {
    for event in [
        Event::Quit { timestamp: 0 },
        Event::Window {
            timestamp: 0,
            window_id: 1,
            win_event: WindowEvent::CloseRequested,
        },
    ] {
        assert!(matches!(action(event), Some(Action::Quit)));
    }
}

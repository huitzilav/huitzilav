// SPDX-License-Identifier: MPL-2.0
use super::peak;
use huitzil_core::{ColorInfo, ContentLightLevel, MasteringDisplay, VideoParams};

#[test]
fn brightest_light_of_the_film() {
    let film = |transfer, max_cll, mastered: u32| VideoParams {
        width: 16,
        height: 16,
        color: Some(ColorInfo {
            primaries: 9,
            transfer,
            matrix: 9,
            full_range: None,
        }),
        mastering_display: Some(MasteringDisplay {
            primaries_xy: [(0, 0); 3],
            white_point_xy: (0, 0),
            max_luminance: mastered * 10_000,
            min_luminance: 0,
        }),
        content_light: Some(ContentLightLevel {
            max_cll,
            max_fall: 0,
        }),
        dolby_vision_config: None,
        frame_rate: None,
        field_order: None,
        sample_aspect_ratio: None,
        rotation_degrees: None,
        fourcc: None,
    };
    assert_eq!(peak(&film(16, 700, 1000)), 700.);
    // Zero means not known.
    assert_eq!(peak(&film(16, 0, 1000)), 1000.);
    assert_eq!(peak(&film(16, 0, 0)), 4000.);
    assert_eq!(peak(&film(18, 700, 4000)), 1000.);
    // The curve needs a peak above white.
    assert_eq!(peak(&film(16, 90, 1000)), 250.);
}

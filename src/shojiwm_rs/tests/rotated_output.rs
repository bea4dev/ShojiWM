//! The logical and usable rects of a rotated output are the ones the
//! compositor lays it out with: the snapshot's resolution is rotated already,
//! so the SDK must not turn it again (issue #262).

mod common;

use std::collections::BTreeMap;

use shojiwm_rs::{compositor::OutputTransform, prelude::*};

const SCALE: f64 = 1.25;
/// A 2560x1440 output over [`SCALE`].
const LANDSCAPE: (f64, f64) = (2048.0, 1152.0);
const PORTRAIT: (f64, f64) = (1152.0, 2048.0);

const OUTPUTS: [(&str, OutputTransform, (f64, f64)); 8] = [
    ("NORMAL", OutputTransform::Normal, LANDSCAPE),
    ("ROTATE-90", OutputTransform::Rotate90, PORTRAIT),
    ("ROTATE-180", OutputTransform::Rotate180, LANDSCAPE),
    ("ROTATE-270", OutputTransform::Rotate270, PORTRAIT),
    ("FLIPPED", OutputTransform::Flipped, LANDSCAPE),
    ("FLIPPED-90", OutputTransform::Flipped90, PORTRAIT),
    ("FLIPPED-180", OutputTransform::Flipped180, LANDSCAPE),
    ("FLIPPED-270", OutputTransform::Flipped270, PORTRAIT),
];

fn setup() {
    COMPOSITOR.output.configure(|_| {
        OUTPUTS
            .into_iter()
            .map(|(name, transform, _)| {
                let mut config = OutputConfig::extend(SCALE);
                config.transform = Some(transform);
                (name.to_owned(), Some(config))
            })
            .collect::<BTreeMap<_, _>>()
    });
}

#[test]
fn a_rotated_output_has_the_rect_it_is_laid_out_with() {
    let mut session = common::Session::new(setup);
    for (name, ..) in OUTPUTS {
        session
            .state
            .create_headless_output(name, 2560, 1440, None)
            .unwrap();
    }
    // The configuration arrives with a scheduler tick.
    for _ in 0..40 {
        session.roundtrip();
    }

    for (name, _, size) in OUTPUTS {
        let laid_out = session
            .state
            .space
            .outputs()
            .find(|output| output.name() == name)
            .and_then(|output| session.state.space.output_geometry(output))
            .unwrap();
        let expected = Rect::new(
            laid_out.loc.x as f64,
            laid_out.loc.y as f64,
            laid_out.size.w as f64,
            laid_out.size.h as f64,
        );
        assert_eq!((expected.width, expected.height), size, "{name}");
        assert_eq!(
            COMPOSITOR.output.logical_rect(name),
            Some(expected),
            "{name}"
        );
        // No layer reserves anything.
        assert_eq!(COMPOSITOR.layer.usable_area(name), Some(expected), "{name}");
    }
}

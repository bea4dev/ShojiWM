//! Which output a mirror (`mode: "mirror"`) shows.
//!
//! A mirror covers the same part of the desktop as its source, so windows are
//! on both by themselves. Layer surfaces and lock surfaces belong to one
//! output, though: the mirror draws those of its source ([`content_output`]).
//! Clients are not told of a mirror (it has no wl_output global), so they put
//! nothing on it that nobody would see.

use std::sync::Mutex;

use smithay::output::{Output, WeakOutput};

struct MirrorSource(Mutex<Option<WeakOutput>>);

/// Makes `output` a mirror of `source`, or an output of its own again.
pub(crate) fn set_source(output: &Output, source: Option<&Output>) {
    let user_data = output.user_data();
    user_data.insert_if_missing_threadsafe(|| MirrorSource(Mutex::new(None)));
    if let Some(slot) = user_data.get::<MirrorSource>() {
        *slot.0.lock().unwrap_or_else(|error| error.into_inner()) = source.map(Output::downgrade);
    }
}

/// The output `output` mirrors, if it is a mirror.
pub fn source(output: &Output) -> Option<Output> {
    let slot = output.user_data().get::<MirrorSource>()?;
    slot.0
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()?
        .upgrade()
}

/// The output whose layer and lock surfaces are seen on `output`: the one it
/// mirrors, else itself.
pub fn content_output(output: &Output) -> Output {
    source(output).unwrap_or_else(|| output.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::output::{PhysicalProperties, Subpixel};

    fn output(name: &str) -> Output {
        Output::new(
            name.into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        )
    }

    #[test]
    fn a_mirror_shows_what_is_on_its_source_until_it_is_none() {
        let (panel, projector) = (output("eDP-1"), output("DP-1"));
        assert_eq!(content_output(&projector), projector);
        set_source(&projector, Some(&panel));
        assert_eq!(source(&projector), Some(panel.clone()));
        assert_eq!(content_output(&projector), panel);
        assert_eq!(content_output(&panel), panel);
        set_source(&projector, None);
        assert_eq!(content_output(&projector), projector);
        // Unplugged while it was mirrored.
        set_source(&projector, Some(&panel));
        drop(panel);
        assert_eq!(content_output(&projector), projector);
    }
}

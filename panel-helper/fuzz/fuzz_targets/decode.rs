//! Whatever picture an application hands the helper (an encoded file, a tray pixmap, a
//! notification's `image-data`), decoding ends in pixels or an error, never a panic (01 §5.6,
//! §14.2 HLP.13). The input's layout is `skarn_panel_helper::images::fuzzing::decode`'s.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    skarn_panel_helper::images::fuzzing::decode(data);
});

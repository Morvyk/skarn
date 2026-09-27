//! Whatever body a notification carries, parsing its markup ends in spans within 01 §5.7's bounds
//! whose text is a subsequence of the input with its entities decoded, never a panic (contract A9,
//! 01 §14.2 HLP.3). The checks are `skarn_panel_helper::services::markup::fuzzing::markup`'s.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    skarn_panel_helper::services::markup::fuzzing::markup(data);
});

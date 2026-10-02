//! Whatever Skarn sends, the helper's reassembly and decoding of the panel link end in a message
//! or an error, never a panic, and never leave a secret in an error text (05 §5.2). The input is
//! a sequence of packets as `skarn_panel_proto::fuzzing::decode_packets` describes.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    skarn_panel_proto::fuzzing::decode_to_helper(data);
});

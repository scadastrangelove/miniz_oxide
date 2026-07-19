//! Regression tests for the `serde` feature on `DecompressorOxide`.
//!
//! `DecompressorOxide` derives `Serialize`/`Deserialize` (behind the non-default
//! "serde" feature) so a decompression state can be persisted and resumed across
//! a process boundary. Because the derive exposes every private field, a
//! maliciously-crafted serialized blob can put the decompressor into a state
//! that the normal state-machine transitions would never allow (e.g. an
//! out-of-spec `table_sizes`, or a `state`/`block_type` combination that is
//! inconsistent with each other). Feeding such a deserialized instance into
//! `decompress()` used to reach an unchecked slice/subtraction and panic
//! instead of returning a clean error.
//!
//! See <https://github.com/Frommi/miniz_oxide/issues/201>.
#![cfg(feature = "serde")]

use miniz_oxide::inflate::core::inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
use miniz_oxide::inflate::core::{decompress, DecompressorOxide};
use miniz_oxide::inflate::TINFLStatus;

/// Take a valid, freshly-created `DecompressorOxide`, serialize it to a
/// `serde_json::Value`, then tamper with a handful of fields to reproduce
/// the invalid combination described in issue #201:
/// `state = ReadLitlenDistTablesCodeSize`, `block_type = 0`,
/// `table_sizes = [500, 0, 4]` (LITLEN_TABLE size of 500 is out of the
/// RFC1951-mandated <=286 range), and `counter = 500` so the state machine's
/// terminal branch fires immediately without consuming any input.
fn tampered_decompressor_json() -> serde_json::Value {
    let r = DecompressorOxide::new();
    let mut value = serde_json::to_value(&r).expect("serialize baseline DecompressorOxide");

    let obj = value.as_object_mut().expect("DecompressorOxide serializes to a JSON object");
    obj.insert("state".to_string(), serde_json::json!("ReadLitlenDistTablesCodeSize"));
    obj.insert("block_type".to_string(), serde_json::json!(0));
    obj.insert("table_sizes".to_string(), serde_json::json!([500, 0, 4]));
    obj.insert("counter".to_string(), serde_json::json!(500));

    value
}

/// Before the fix: deserializing the tampered blob succeeds (no invariant
/// checking happens outside the normal state-machine path), and feeding the
/// resulting `DecompressorOxide` into `decompress()` panics with an
/// out-of-bounds slice range instead of returning an error.
///
/// After the fix: either the deserialization itself must reject the invalid
/// combination, or `decompress()` must return a `TINFLStatus` error rather
/// than panicking. This test asserts the fixed (safe) behavior; run it
/// against the pre-fix source to confirm it instead panics.
#[test]
fn tampered_serialized_state_does_not_panic() {
    let value = tampered_decompressor_json();

    let result: Result<DecompressorOxide, _> = serde_json::from_value(value);

    match result {
        Err(_) => {
            // Good: the invalid combination was rejected at deserialization time.
        }
        Ok(mut r) => {
            // If deserialization didn't reject it, decompress() must still
            // handle the bogus state gracefully instead of panicking.
            let mut out = [0u8; 64];
            let (status, _in_consumed, _out_consumed) = decompress(
                &mut r,
                &[],
                &mut out,
                0,
                TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
            );
            assert_ne!(
                status,
                TINFLStatus::Done,
                "a corrupted decompressor state must not report success"
            );
        }
    }
}

/// Sanity check: a legitimate serialize -> deserialize round trip of valid
/// decompressor state must keep working after the fix.
#[test]
fn legitimate_round_trip_still_works() {
    let r = DecompressorOxide::new();
    let json = serde_json::to_string(&r).expect("serialize");
    let r2: DecompressorOxide = serde_json::from_str(&json).expect("deserialize valid state");

    // A freshly round-tripped decompressor should behave identically to a
    // fresh one: decompressing an empty zlib-less deflate stream consisting
    // of a single empty stored/fixed block etc. is out of scope here, so we
    // just assert it still functions well enough to run without panicking
    // and report a real (non-Done-without-work) status on empty input.
    let mut out = [0u8; 64];
    let mut r2 = r2;
    let (status, _in_consumed, _out_consumed) = decompress(
        &mut r2,
        &[],
        &mut out,
        0,
        TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
    );
    // With no input and no HAS_MORE_INPUT flag, a fresh decompressor should
    // report that it failed to make progress rather than panicking or
    // falsely succeeding.
    assert_eq!(status, TINFLStatus::FailedCannotMakeProgress);
}

/// Round trip a decompressor that has been driven through real, valid
/// compressed data partway (a genuine mid-stream resume) and confirm state
/// round-trips and decompression can continue correctly after
/// deserialization.
#[test]
fn valid_mid_stream_round_trip_continues_correctly() {
    use miniz_oxide::deflate::compress_to_vec;
    use miniz_oxide::inflate::core::inflate_flags::TINFL_FLAG_HAS_MORE_INPUT;

    let input_data = b"Hello, hello, hello! This is a test of serde round-tripping a real decompressor state, repeated repeated repeated for compressibility.".to_vec();
    let compressed = compress_to_vec(&input_data, 6);

    let mut r = DecompressorOxide::new();
    let mut out = vec![0u8; input_data.len() + 64];

    // Feed the compressed data one byte at a time, round-tripping the
    // decompressor state through serde after every step, to make sure a
    // legitimate incremental/resumable use case still works after the fix.
    let mut in_pos = 0usize;
    let mut out_pos = 0usize;
    loop {
        let chunk_end = core::cmp::min(in_pos + 1, compressed.len());
        let (status, in_consumed, out_consumed) = decompress(
            &mut r,
            &compressed[in_pos..chunk_end],
            &mut out,
            out_pos,
            TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF | TINFL_FLAG_HAS_MORE_INPUT,
        );
        in_pos += in_consumed;
        out_pos += out_consumed;

        // Round-trip through serde_json after each step.
        let json = serde_json::to_string(&r).expect("serialize mid-stream state");
        r = serde_json::from_str(&json).expect("deserialize mid-stream state");

        match status {
            TINFLStatus::Done => break,
            TINFLStatus::NeedsMoreInput | TINFLStatus::HasMoreOutput => {
                if in_pos >= compressed.len() && status == TINFLStatus::NeedsMoreInput {
                    panic!("ran out of input before decompression finished");
                }
                continue;
            }
            other => panic!("unexpected status during mid-stream decompression: {other:?}"),
        }
    }

    assert_eq!(&out[..out_pos], &input_data[..]);
}

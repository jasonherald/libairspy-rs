//! These four commands print C-style usage after a failed operation.
//! A second failure while reporting it must reach the exit policy.

use std::io;

#[test]
fn usage_propagates_truncated_output_on_every_line() {
    let mut expected = Vec::new();
    super::usage(&mut expected).expect("usage");
    assert!(expected.ends_with(b"\n"));
    for (limit, _) in expected
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'\n')
    {
        let mut buffer = vec![0; limit];
        let error = super::usage(&mut buffer.as_mut_slice()).expect_err("truncated line");
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        assert_eq!(buffer, expected[..limit]);
    }
}

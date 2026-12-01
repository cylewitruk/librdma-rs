//! Loads `librdma.dylib` and resolves its symbols. Never opens a device.

use librdma_sys::LibRdma;

#[test]
fn loads_or_reports_unavailable() {
    match LibRdma::get() {
        Ok(lib) => eprintln!("loaded {lib:?}"),
        Err(error) => {
            assert_eq!(error.symbol(), None, "library loaded but {error}");
            eprintln!("SKIPPED loads_or_reports_unavailable: {error}");
        }
    }
}

#[test]
fn get_is_idempotent() {
    let first = LibRdma::get().map(std::ptr::from_ref);
    let second = LibRdma::get().map(std::ptr::from_ref);
    assert_eq!(first.is_ok(), second.is_ok());
    if let (Ok(a), Ok(b)) = (first, second) {
        assert_eq!(a, b);
    }
}

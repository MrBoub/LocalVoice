//! The Windows exe carries its version info and manifest (see `build.rs`).
#![cfg(windows)]

#[test]
fn exe_has_version_info_and_manifest() {
    let exe = std::fs::read(env!("CARGO_BIN_EXE_LocalVoice")).unwrap();
    let has = |needle: &[u8]| exe.windows(needle.len()).any(|w| w == needle);
    let wide = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    assert!(has(&wide("FileDescription")), "no version info");
    assert!(has(&wide(localvoice::VERSION)), "wrong version");
    assert!(has(b"PerMonitorV2, PerMonitor"), "no manifest");
}

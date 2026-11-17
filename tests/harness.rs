//! Runs the self-test scenarios (two full engines, simulated sound cards,
//! network emulator) as part of `cargo test`. Prints every report so CI logs
//! show latency / glitch numbers even when everything passes.

#[test]
fn selftest_scenarios() {
    let mut failed = Vec::new();
    for s in localvoice::harness::standard_scenarios(1.0) {
        match localvoice::harness::run(&s) {
            Ok(r) => {
                r.print();
                if !r.passed() {
                    failed.push(r.name.clone());
                }
            }
            Err(e) => failed.push(format!("{}: {e}", s.name)),
        }
    }
    assert!(failed.is_empty(), "gefaalde scenario's: {failed:?}");
}
